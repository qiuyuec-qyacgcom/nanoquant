use crate::config::Config;

pub fn run(_args: &[String], _config: &Config) -> i32 {
    eprintln!("ops CLI unavailable: signal model/backtest commands removed");
    2
}
