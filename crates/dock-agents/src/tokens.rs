use chrono::{DateTime, Days, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const USAGE_KEYS: [&str; 4] = ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"];
const AGY_KEYS: [&str; 3] = ["input_tokens", "output_tokens", "cache_read_tokens"];
const SEEN_DAYS: u64 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Totals {
    pub today: u64,
    pub total: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    offsets: BTreeMap<String, u64>,
    days: BTreeMap<NaiveDate, u64>,
    seen: BTreeMap<NaiveDate, Vec<u64>>,
}

pub struct TokenCount {
    file: PathBuf,
    stored: Stored,
    seen: HashSet<u64>,
}

impl TokenCount {
    pub fn open(cache_file: impl Into<PathBuf>) -> Self {
        let file = cache_file.into();
        let stored: Stored = fs::read(&file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let seen = stored.seen.values().flatten().copied().collect();
        Self { file, stored, seen }
    }

    pub fn scan(&mut self, transcripts: &[PathBuf]) -> Totals {
        let today = Local::now().date_naive();
        let mut changed = false;
        for transcript in transcripts {
            changed |= self.read(transcript, today).unwrap_or(false);
        }
        if changed {
            let oldest = today - Days::new(SEEN_DAYS);
            self.stored.seen.retain(|day, _| *day >= oldest);
            self.seen = self.stored.seen.values().flatten().copied().collect();
            let _ = super::write_atomic(&self.file, &serde_json::to_vec(&self.stored).unwrap_or_default());
        }
        Totals { today: self.stored.days.get(&today).copied().unwrap_or(0), total: self.stored.days.values().sum() }
    }

    fn read(&mut self, transcript: &Path, today: NaiveDate) -> Option<bool> {
        let key = transcript.display().to_string();
        let length = fs::metadata(transcript).ok()?.len();
        let offset = self.stored.offsets.get(&key).copied().filter(|offset| *offset <= length).unwrap_or(0);
        if offset == length {
            return Some(false);
        }
        let mut file = fs::File::open(transcript).ok()?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut fresh = Vec::new();
        file.read_to_end(&mut fresh).ok()?;
        let whole = fresh.iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
        for line in fresh[..whole].split(|byte| *byte == b'\n') {
            self.record(&key, line, today);
        }
        self.stored.offsets.insert(key, offset + whole as u64);
        Some(whole > 0)
    }

    fn record(&mut self, key: &str, line: &[u8], today: NaiveDate) -> Option<()> {
        let claude = line.windows(7).any(|part| part == b"\"usage\"");
        let antigravity = !claude && line.windows(18).any(|part| part == b"\"PLANNER_RESPONSE\"");
        if !claude && !antigravity {
            return None;
        }
        let entry: Value = serde_json::from_slice(line).ok()?;
        let (id, day, tokens) = if claude {
            let usage = entry["message"]["usage"].as_object().filter(|_| entry["type"] == "assistant")?;
            let id = fnv(entry["message"]["id"].as_str()?.as_bytes());
            let day = parse_day(entry["timestamp"].as_str(), today);
            let tokens = USAGE_KEYS.iter().filter_map(|key| usage.get(*key)?.as_u64()).sum::<u64>();
            (id, day, tokens)
        } else {
            if entry["type"] != "PLANNER_RESPONSE" {
                return None;
            }
            let step = entry["step_index"].as_u64()?;
            let id = fnv(format!("{key}:{step}").as_bytes());
            let day = parse_day(entry["created_at"].as_str(), today);
            let tokens = AGY_KEYS.iter().filter_map(|key| entry.get(*key)?.as_u64()).sum::<u64>();
            if tokens == 0 {
                return None;
            }
            (id, day, tokens)
        };
        if !self.seen.insert(id) {
            return None;
        }
        *self.stored.days.entry(day).or_default() += tokens;
        self.stored.seen.entry(day).or_default().push(id);
        Some(())
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

fn parse_day(at: Option<&str>, fallback: NaiveDate) -> NaiveDate {
    at.and_then(|at| DateTime::parse_from_rfc3339(at).ok()).map_or(fallback, |at| at.with_timezone(&Local).date_naive())
}

pub fn short(number: u64) -> String {
    let scaled = |size: f64, digits: usize, unit: &str| format!("{:.digits$}{unit}", number as f64 / size);
    match number {
        1_000_000_000.. => scaled(1e9, 2, "B"),
        1_000_000.. => scaled(1e6, 1, "M"),
        1_000.. => scaled(1e3, 0, "K"),
        _ => number.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn line(id: &str, at: &str, tokens: [u64; 4]) -> String {
        let usage = json!({ "input_tokens": tokens[0], "output_tokens": tokens[1], "cache_creation_input_tokens": tokens[2], "cache_read_input_tokens": tokens[3], "service_tier": "standard" });
        json!({ "type": "assistant", "timestamp": at, "message": { "id": id, "model": "claude-test", "usage": usage } }).to_string() + "\n"
    }

    fn append(file: &Path, text: &str) {
        fs::OpenOptions::new().create(true).append(true).open(file).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn scan_counts_each_message_once_and_only_reads_what_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, first, second) = (dir.path().join("tokens.json"), dir.path().join("a.jsonl"), dir.path().join("b.jsonl"));
        let now = Local::now().to_rfc3339();
        let mut count = TokenCount::open(&cache);
        assert_eq!(count.scan(&[first.clone()]), Totals::default());

        append(&first, &line("m1", &now, [1, 2, 3, 4]));
        append(&first, &line("m1", &now, [1, 2, 3, 4]));
        append(&first, "{\"type\":\"user\",\"message\":{\"usage\":{\"input_tokens\":999}}}\nnot json \"usage\"\n");
        append(&first, &line("old", "2026-01-02T12:00:00Z", [100, 0, 0, 0]));
        append(&first, line("cut", &now, [5000, 0, 0, 0]).trim_end());
        let paths = [first.clone(), second.clone(), dir.path().join("missing.jsonl")];
        assert_eq!(count.scan(&paths), Totals { today: 10, total: 110 });
        assert_eq!(count.scan(&paths), Totals { today: 10, total: 110 });

        append(&first, "\n");
        append(&second, &line("m1", &now, [1, 2, 3, 4]));
        append(&second, &line("m2", &now, [20, 0, 0, 0]));
        assert_eq!(count.scan(&paths), Totals { today: 5030, total: 5130 });

        let mut reopened = TokenCount::open(&cache);
        assert_eq!(reopened.scan(&paths), Totals { today: 5030, total: 5130 });
        fs::write(&first, line("m3", &now, [7, 0, 0, 0])).unwrap();
        assert_eq!(reopened.scan(&paths), Totals { today: 5037, total: 5137 });
        fs::write(&second, line("m2", &now, [20, 0, 0, 0]) + &line("m1", &now, [1, 2, 3, 4])).unwrap();
        assert_eq!(reopened.scan(&paths), Totals { today: 5037, total: 5137 });

        let stored: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        assert_eq!(stored["offsets"][first.display().to_string()], fs::metadata(&first).unwrap().len());
        assert!(stored["seen"].get("2026-01-02").is_none());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn scan_counts_antigravity_transcripts_once() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, log) = (dir.path().join("tokens.json"), dir.path().join("transcript.jsonl"));
        let now = Local::now().to_rfc3339();
        let mut count = TokenCount::open(&cache);
        append(&log, &(json!({ "step_index": 0, "type": "USER_INPUT", "created_at": now }).to_string() + "\n"));
        append(&log, &(json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "created_at": now, "input_tokens": 1000, "cache_read_tokens": 250, "output_tokens": 50 }).to_string() + "\n"));
        append(&log, &(json!({ "step_index": 2, "type": "PLANNER_RESPONSE", "created_at": "2026-01-02T12:00:00Z", "input_tokens": 500, "cache_read_tokens": 0, "output_tokens": 100 }).to_string() + "\n"));
        assert_eq!(count.scan(&[log.clone()]), Totals { today: 1300, total: 1900 });
        assert_eq!(count.scan(&[log.clone()]), Totals { today: 1300, total: 1900 });
    }

    #[test]
    fn short_reads_like_the_card() {
        let shown: Vec<String> = [0, 999, 1_000, 340_400, 999_499, 1_234_567, 204_115_365, 47_478_576_427].into_iter().map(short).collect();
        assert_eq!(shown, ["0", "999", "1K", "340K", "999K", "1.2M", "204.1M", "47.48B"]);
    }
}
