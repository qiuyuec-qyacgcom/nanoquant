//! 点时特征纯函数：只依赖 `nanoquant-model-sdk`，不引用主 crate 其它模块。
//!
//! `tests/feature_leakage.rs` 通过 `#[path]` 直接引入本文件，因此这里的函数
//! 必须保持无副作用、无全局状态，并且不能读取系统当前时间。
