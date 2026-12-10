// Audit log helpers — parameter redaction and UTC timestamp formatting.

use serde_json::{json, Value};

const REDACT_KEYS: &[&str] = &[
    "content",
    "query",
    "entry",
    "text",
    "document",
    "content_preview",
];

pub(crate) fn redact_params(params: &Value) -> Value {
    let Some(obj) = params.as_object() else {
        return params.clone();
    };
    let mut safe = serde_json::Map::new();
    for (k, v) in obj {
        if REDACT_KEYS.contains(&k.as_str()) {
            let redacted = match v.as_str() {
                Some(s) => format!("[REDACTED {} chars]", s.len()),
                None => "[REDACTED]".to_string(),
            };
            safe.insert(k.clone(), json!(redacted));
        } else {
            safe.insert(k.clone(), v.clone());
        }
    }
    Value::Object(safe)
}

fn is_leap_year(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

pub(crate) fn format_ts(secs: u64) -> String {
    let mut remaining_days = secs / 86400;
    let time = secs % 86400;
    let mut year = 1970u64;
    loop {
        let year_days = if is_leap_year(year) { 366 } else { 365 };
        if remaining_days < year_days {
            break;
        }
        remaining_days -= year_days;
        year += 1;
    }
    let month_days: [u64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1u64;
    for (i, &md) in month_days.iter().enumerate() {
        let mdays = if i == 1 && is_leap_year(year) { 29 } else { md };
        if remaining_days < mdays {
            break;
        }
        remaining_days -= mdays;
        month += 1;
    }
    let day = remaining_days + 1;
    let hour = time / 3600;
    let min = (time % 3600) / 60;
    let sec = time % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_redact_params_basic() {
        let params = json!({"wing": "w", "room": "r", "content": "secret"});
        let result = redact_params(&params);
        assert_eq!(result["wing"], "w");
        assert_eq!(result["room"], "r");
        assert!(result["content"].as_str().unwrap().contains("REDACTED"));
    }

    #[test]
    fn test_redact_params_query() {
        let params = json!({"query": "confidential", "wing": "w"});
        let result = redact_params(&params);
        assert!(result["query"].as_str().unwrap().contains("REDACTED"));
        assert_eq!(result["wing"], "w");
    }

    #[test]
    fn test_redact_params_multiple_keys() {
        let params = json!({
            "content": "a", "query": "b", "text": "c",
            "entry": "d", "document": "e", "wing": "f"
        });
        let result = redact_params(&params);
        assert!(result["content"].as_str().unwrap().contains("REDACTED"));
        assert!(result["query"].as_str().unwrap().contains("REDACTED"));
        assert!(result["text"].as_str().unwrap().contains("REDACTED"));
        assert!(result["entry"].as_str().unwrap().contains("REDACTED"));
        assert!(result["document"].as_str().unwrap().contains("REDACTED"));
        assert_eq!(result["wing"], "f");
    }

    #[test]
    fn test_format_ts() {
        let ts = format_ts(0);
        assert_eq!(ts, "1970-01-01 00:00:00");
    }
}
