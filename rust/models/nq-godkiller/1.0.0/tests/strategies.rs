use std::fs;
use std::path::Path;

use nq_godkiller::expr::Expr;

#[test]
fn strategy_expressions_parse() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("strategies");
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        if path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap()
            .starts_with('_')
        {
            continue;
        }
        let strategy: nq_godkiller::Strategy =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for (label, text) in [
            ("long", &strategy.long_when),
            ("short", &strategy.short_when),
        ] {
            if let Err(error) = Expr::parse(text) {
                panic!("{} {}: {} => {}", strategy.id, label, text, error);
            }
        }
        if let Some(score) = &strategy.score {
            if let Err(error) = Expr::parse(score) {
                panic!("{} score: {} => {}", strategy.id, score, error);
            }
        }
    }
}
