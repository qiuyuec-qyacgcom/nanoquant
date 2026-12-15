//! SQLite 访问。只打开现有主库，绝不建表，避免把历史数据旁路成一个空库。

use rusqlite::{Connection, OpenFlags};

/// 只读查询连接：文件库走独立连接池，内存库或打开失败时回退主连接锁。
pub enum DbRead<'a> {
    Shared(std::sync::MutexGuard<'a, Connection>),
    /// 从进程内只读池借出的连接；Drop 时归还，避免每次请求都重新打开 SQLite。
    Pooled {
        conn: Option<Connection>,
        pool: std::sync::Arc<ReadPool>,
    },
}

impl std::ops::Deref for DbRead<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            DbRead::Shared(guard) => guard,
            DbRead::Pooled { conn, .. } => conn.as_ref().expect("池化读取连接已被取走"),
        }
    }
}

impl Drop for DbRead<'_> {
    fn drop(&mut self) {
        if let DbRead::Pooled { conn, pool } = self {
            if let Some(conn) = conn.take() {
                if let Ok(mut conns) = pool.conns.lock() {
                    if conns.len() < READ_POOL_LIMIT {
                        conns.push(conn);
                    }
                }
            }
        }
    }
}

/// 每个库最多保留的只读连接数。
const READ_POOL_LIMIT: usize = 4;

pub(crate) struct ReadPool {
    conns: std::sync::Mutex<Vec<Connection>>,
}

fn read_pools(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<ReadPool>>> {
    static POOLS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<ReadPool>>>,
    > = std::sync::OnceLock::new();
    POOLS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn open_read_conn(path: &str) -> Option<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.execute_batch(
        "PRAGMA query_only=ON; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;",
    )
    .ok()?;
    let has_settings: bool = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='app_settings'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    has_settings.then_some(conn)
}

#[derive(Clone)]
pub struct Db {
    pub path: String,
    pub conn: std::sync::Arc<std::sync::Mutex<Connection>>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Db")
    }
}

#[derive(Debug)]
pub enum DbError {
    Missing(String),
    Schema(String),
    Sqlite(String),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbError::Missing(p) => write!(f, "数据库不存在: {p}"),
            DbError::Schema(m) => write!(f, "数据库结构不符: {m}"),
            DbError::Sqlite(m) => write!(f, "数据库错误: {m}"),
        }
    }
}

impl Db {
    /// 打开已有库并校验 `app_settings` 表存在。路径不存在或表缺失都拒绝。
    pub fn open(path: &str) -> Result<Self, DbError> {
        if !std::path::Path::new(path).is_file() {
            return Err(DbError::Missing(path.to_string()));
        }
        let conn = Connection::open(path).map_err(|e| DbError::Sqlite(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; \
             PRAGMA synchronous=NORMAL; \
             PRAGMA busy_timeout=5000; \
             PRAGMA wal_autocheckpoint=1000; \
             PRAGMA foreign_keys=ON;",
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let exists: bool = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='app_settings'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        if !exists {
            return Err(DbError::Schema(format!("{path} 缺少 app_settings 表")));
        }
        Ok(Self {
            path: path.to_string(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        })
    }

    /// 取主连接锁。互斥量曾被毒化（持锁线程 panic）时忽略中毒标记继续使用，
    /// 让单次线程崩溃不再连锁放大成后续请求全线 panic。
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 只读查询入口。文件库从进程内 `query_only` 连接池借出连接，
    /// 避免每次请求都重新打开 SQLite、也避免和写事务抢主连接锁；
    /// 内存库、文件不存在、打开失败或 schema 不匹配时回退主连接，绝不 panic。
    pub fn read(&self) -> Result<DbRead<'_>, String> {
        if self.path.is_empty()
            || self.path == ":memory:"
            || !std::path::Path::new(&self.path).is_file()
        {
            return self.shared();
        }
        let Ok(mut pools) = read_pools().lock() else {
            return self.shared();
        };
        let pool = pools
            .entry(self.path.clone())
            .or_insert_with(|| {
                std::sync::Arc::new(ReadPool {
                    conns: std::sync::Mutex::new(Vec::new()),
                })
            })
            .clone();
        drop(pools);
        let cached = pool.conns.lock().ok().and_then(|mut conns| conns.pop());
        let Some(conn) = cached.or_else(|| open_read_conn(&self.path)) else {
            return self.shared();
        };
        Ok(DbRead::Pooled {
            conn: Some(conn),
            pool,
        })
    }

    fn shared(&self) -> Result<DbRead<'_>, String> {
        // 回退主连接锁：调用方若同时持有这把锁，同线程重入必死锁（历史事故）。
        // 内存库是正常路径；文件库回退说明只读连接打不开（库被替换/移动/schema 不符），必须留痕。
        if !self.path.is_empty() && self.path != ":memory:" {
            tracing::warn!(
                path = %self.path,
                "只读连接不可用，回退主连接锁；持有主连接锁时调用 read() 会死锁"
            );
        }
        Ok(DbRead::Shared(self.lock()))
    }

    /// 用库里的 security 组构造鉴权状态；缺字段时回退到安全默认值。
    pub fn auth_state(&self, master_key: Vec<u8>, salt: String) -> crate::auth::AuthState {
        use std::sync::{Arc, Mutex};
        let group = self
            .setting("security")
            .ok()
            .flatten()
            .unwrap_or(serde_json::Value::Null);
        let str_field = |k: &str, d: &str| {
            group
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or(d)
                .to_string()
        };
        let security = crate::auth::Security {
            username: str_field("username", "admin"),
            password_hash: str_field("password_hash", ""),
            password_is_default: group
                .get("password_is_default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            token_version: group
                .get("token_version")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            session_ttl_hours: group
                .get("session_ttl_hours")
                .and_then(|v| v.as_i64())
                .unwrap_or(12),
            master_key,
            salt,
        };
        let limit = group
            .get("login_fail_limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(8) as usize;
        let window = group
            .get("login_fail_window_sec")
            .and_then(|v| v.as_i64())
            .unwrap_or(600);
        crate::auth::AuthState {
            security: Arc::new(Mutex::new(security)),
            throttle: Arc::new(Mutex::new(crate::auth::LoginThrottle::new(limit, window))),
            db: Some(self.clone()),
        }
    }

    /// 原子更新认证相关字段，保留 security 组中的其它配置。
    pub fn update_security_password(
        &self,
        password_hash: &str,
        password_is_default: bool,
        token_version: i64,
    ) -> Result<(), DbError> {
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let raw: String = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key = 'security'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let mut value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| DbError::Schema(format!("security 配置不是合法 JSON: {e}")))?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| DbError::Schema("security 配置必须是 JSON 对象".into()))?;
        object.insert(
            "password_hash".into(),
            serde_json::Value::String(password_hash.into()),
        );
        object.insert(
            "password_is_default".into(),
            serde_json::Value::Bool(password_is_default),
        );
        object.insert(
            "token_version".into(),
            serde_json::Value::Number(token_version.into()),
        );
        tx.execute(
            "UPDATE app_settings SET value = ?1, updated_at = ?2 WHERE key = 'security'",
            rusqlite::params![
                serde_json::to_string(&value).map_err(|e| DbError::Schema(e.to_string()))?,
                crate::now()
            ],
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
        tx.commit().map_err(|e| DbError::Sqlite(e.to_string()))?;
        Ok(())
    }

    /// 读取一个配置组的 JSON 值；组不存在返回 None。
    pub fn setting(&self, group: &str) -> Result<Option<serde_json::Value>, DbError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT value FROM app_settings WHERE key = ?1")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let mut rows = stmt
            .query([group])
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        match rows.next().map_err(|e| DbError::Sqlite(e.to_string()))? {
            None => Ok(None),
            Some(row) => {
                let raw: String = row.get(0).map_err(|e| DbError::Sqlite(e.to_string()))?;
                let value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
                Ok(Some(value))
            }
        }
    }
}

/// 当前交易模式：优先 `engine_state.mode`，回退 `app_settings.engine.mode`，默认 `demo`。
pub(crate) fn current_mode(db: &Db) -> String {
    db.conn
        .lock()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|mode| !mode.is_empty())
        .or_else(|| {
            db.setting("engine")
                .ok()
                .flatten()
                .and_then(|value| {
                    value
                        .get("mode")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from)
                })
        })
        .unwrap_or_else(|| "demo".to_string())
}

/// 启用中的交易池标的，按展示顺序返回。
pub(crate) fn enabled_symbols(db: &Db) -> Vec<String> {
    let Ok(conn) = db.conn.lock() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT symbol FROM trading_symbols WHERE enabled != 0 ORDER BY sort_order, symbol",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// 判断表是否存在。
pub(crate) fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .unwrap_or(false)
}

/// JSON 值转 SQLite 绑定值：整型优先，其余按实数或文本落库。
pub(crate) fn json_to_sql(value: &serde_json::Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as SqlValue;
    use serde_json::Value;
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| number.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

/// 判断表是否存在指定列（兼容旧库/测试夹具的缺列场景）。
pub(crate) fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    for name in rows.flatten() {
        if name == column {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_missing_database_and_names_the_path() {
        let path = "this-database-does-not-exist.db";
        let err = Db::open(path).unwrap_err();
        assert!(err.to_string().contains(path), "错误信息应包含路径: {err}");
    }

    #[test]
    fn reads_security_group_from_real_database() {
        let path = format!("{}/../../data/nanoquant.db", env!("CARGO_MANIFEST_DIR"));
        if !std::path::Path::new(&path).exists() {
            eprintln!("跳过：本地主库不存在（{path}）");
            return;
        }
        let db = Db::open(&path).expect("现有主库应能打开");
        let value = db.setting("security").unwrap().expect("security 组应存在");
        assert!(value.get("username").is_some(), "security 组应含 username");
        assert!(value
            .get("password_hash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .starts_with("pbkdf2_sha256$"));
    }

    fn seeded_file_db(name: &str) -> (std::path::PathBuf, Db) {
        let path = std::env::temp_dir().join(format!("nq-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE probe(id INTEGER PRIMARY KEY, label TEXT); \
             INSERT INTO app_settings VALUES('engine','{}',0); \
             INSERT INTO probe VALUES(1,'alpha');",
        )
        .unwrap();
        drop(conn);
        let db = Db::open(path.to_str().unwrap()).unwrap();
        (path, db)
    }

    #[test]
    fn read_uses_separate_connection_for_file_db() {
        let (path, db) = seeded_file_db("read-separate");
        let read = db.read().expect("文件库应能开独立只读连接");
        assert!(
            matches!(&read, DbRead::Pooled { .. }),
            "文件库应使用独立连接"
        );
        let label: String = read
            .query_row("SELECT label FROM probe WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(label, "alpha");
        drop(read);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_connections_are_returned_to_the_pool() {
        let (path, db) = seeded_file_db("read-pool");
        drop(db.read().unwrap());
        let pooled = read_pools()
            .lock()
            .unwrap()
            .get(&db.path)
            .expect("读取后应注册连接池")
            .conns
            .lock()
            .unwrap()
            .len();
        assert_eq!(pooled, 1, "只读连接 Drop 后必须归还池中");

        let again = db.read().unwrap();
        assert!(matches!(&again, DbRead::Pooled { .. }));
        let label: String = again
            .query_row("SELECT label FROM probe WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(label, "alpha");
        drop(again);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_falls_back_for_memory_db() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE probe(id INTEGER PRIMARY KEY, label TEXT); \
             INSERT INTO probe VALUES(1,'mem');",
        )
        .unwrap();
        let db = Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        let read = db.read().expect("内存库应回退主连接");
        assert!(matches!(&read, DbRead::Shared(_)), "内存库应回退主连接");
        let label: String = read
            .query_row("SELECT label FROM probe WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(label, "mem");
    }

    #[test]
    fn read_connection_is_query_only() {
        let (path, db) = seeded_file_db("read-query-only");
        let read = db.read().expect("文件库应能开独立只读连接");
        assert!(
            matches!(&read, DbRead::Pooled { .. }),
            "文件库应使用独立连接"
        );
        assert!(
            read.execute("INSERT INTO probe(id, label) VALUES(2, 'nope')", [])
                .is_err(),
            "只读连接必须拒绝写入"
        );
        drop(read);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_does_not_block_on_main_connection() {
        let (path, db) = seeded_file_db("read-not-block");
        let guard = db.lock();
        let read = db.read().expect("主连接持锁时仍应取出独立连接");
        assert!(
            matches!(&read, DbRead::Pooled { .. }),
            "文件库应使用独立连接"
        );
        let label: String = read
            .query_row("SELECT label FROM probe WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(label, "alpha", "主连接持锁不应阻塞只读查询");
        drop(read);
        drop(guard);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lock_recovers_after_poison() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE probe(id INTEGER PRIMARY KEY, label TEXT); \
             INSERT INTO probe VALUES(1,'recovered');",
        )
        .unwrap();
        let db = Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        let worker = db.clone();
        let _ = std::thread::spawn(move || {
            let _guard = worker.lock();
            panic!("故意持锁 panic，让互斥量中毒");
        })
        .join();
        assert!(db.conn.is_poisoned(), "线程 panic 后互斥量应处于中毒状态");
        let label: String = db
            .lock()
            .query_row("SELECT label FROM probe WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(label, "recovered", "中毒后仍应能通过 db.lock() 正常查询");
    }

    #[test]
    fn refuses_database_without_settings_table() {
        let path = std::env::temp_dir().join("nq-empty.db");
        let _ = std::fs::remove_file(&path);
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE other(id INTEGER);")
            .unwrap();
        let err = Db::open(path.to_str().unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("app_settings"),
            "应指出缺表: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
