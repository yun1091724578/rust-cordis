use cordis_host::patch::{dump_entries, parse_entries, parse_inject, parse_patches};
use serde_json::{json, Value};

struct Rng(u64);

impl Rng {
    fn from_env() -> (Self, u64) {
        let seed = std::env::var("CORDIS_PROP_SEED")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0xD1B5_4A32_D192_ED03);
        (Self(seed), seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn gen_ident(&mut self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next_u64() % 1000)
    }

    fn gen_safe_str(&mut self, max_len: usize) -> String {
        const CHARS: &[char] = &['a', 'b', 'c', '1', '2', '_', '-', ' ', '中', '文'];
        let n = 1 + self.gen_range(max_len);
        (0..n).map(|_| CHARS[self.gen_range(CHARS.len())]).collect()
    }

    fn gen_json_value(&mut self, depth: usize) -> Value {
        if depth == 0 {
            return match self.gen_range(4) {
                0 => Value::Null,
                1 => Value::Bool(self.gen_bool()),
                2 => json!((self.next_u64() % 10_000) as i64),
                _ => Value::String(self.gen_safe_str(12)),
            };
        }
        match self.gen_range(5) {
            0 => Value::Bool(self.gen_bool()),
            1 => json!((self.next_u64() % 10_000) as i64),
            2 => Value::String(self.gen_safe_str(12)),
            3 => Value::Array(
                (0..self.gen_range(4))
                    .map(|_| self.gen_json_value(depth - 1))
                    .collect(),
            ),
            _ => {
                let mut m = serde_json::Map::new();
                for i in 0..self.gen_range(4) {
                    m.insert(format!("k{i}"), self.gen_json_value(depth - 1));
                }
                Value::Object(m)
            }
        }
    }
}

fn iters(default_iters: usize) -> usize {
    std::env::var("CORDIS_PROP_ITERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default_iters)
}

fn mutate_yaml(rng: &mut Rng, base: &str) -> String {
    const TOKENS: &[&str] = &[
        "!!js ", ": ", "\n  ", "\"", "'", "#", "{", "}", "[", "]", "null", "true", "~", "\t",
        "group:",
    ];
    let mut s = base.to_string();
    let ops = 1 + rng.gen_range(5);
    for _ in 0..ops {
        let mut idx = rng.gen_range(s.len().max(1));
        while idx > 0 && !s.is_char_boundary(idx) {
            idx -= 1;
        }
        match rng.gen_range(3) {
            0 => {
                let tok = TOKENS[rng.gen_range(TOKENS.len())];
                if idx <= s.len() {
                    s.insert_str(idx, tok);
                }
            }
            1 => {
                s.truncate(idx);
            }
            _ => {
                s = format!("{}\n{}", rng.gen_safe_str(24), s);
            }
        }
    }
    s
}

#[test]
fn fuzz_parse_entries_patches_and_inject_never_panic() {
    const SEEDS: &[&str] = &[
        "plugins:\n  a:1:\n    name: a\n    disabled: !!js ctx.flag\n    config:\n      x: 1\n",
        "plugins:\n  ~group:\n    isolate: true\n    startup: optional\n    children:\n      b:2:\n        name: b\n",
        "plugins:\n  c:1:\n    inject:\n      required: [svc@1]\n      optional: [opt@1]\n",
    ];
    let (mut rng, seed) = Rng::from_env();
    let n = iters(400);

    for iter in 0..n {
        let base = SEEDS[rng.gen_range(SEEDS.len())];
        let mutated = mutate_yaml(&mut rng, base);
        let random_val = rng.gen_json_value(3);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = parse_entries(&mutated);
            let _ = parse_patches(&mutated);
            let _ = parse_inject(&random_val);
        }));
        if res.is_err() {
            panic!("seed={seed} iter={iter}: parser panicked on yaml={mutated:?} inject={random_val:?}");
        }
    }
}

#[test]
fn prop_valid_entries_dump_and_reparse_idempotent() {
    let (mut rng, seed) = Rng::from_env();
    let n = iters(150);

    for iter in 0..n {
        let count = 1 + rng.gen_range(4);
        let mut plugins_arr = Vec::new();
        for i in 0..count {
            let id = format!("row-{i}:{}", rng.next_u64() % 100);
            let name = rng.gen_ident("plugin");
            let disabled = rng.gen_bool();
            let startup = if rng.gen_bool() {
                "required"
            } else {
                "optional"
            };
            let config = json!({
                "flag": rng.gen_bool(),
                "limit": (rng.next_u64() % 500) + 1,
                "label": rng.gen_safe_str(10),
            });
            let mut row = serde_json::Map::new();
            row.insert("id".into(), json!(id));
            row.insert("name".into(), json!(name));
            row.insert("disabled".into(), json!(disabled));
            row.insert("startup".into(), json!(startup));
            row.insert("config".into(), config);
            if rng.gen_bool() {
                row.insert(
                    "inject".into(),
                    json!({
                        "required": ["dep@1"],
                        "optional": ["opt@1"],
                    }),
                );
            }
            plugins_arr.push(Value::Object(row));
        }
        let doc = Value::Array(plugins_arr);
        let yaml = serde_yaml::to_string(&doc).expect("serialize test yaml");

        let parsed_1 = parse_entries(&yaml)
            .unwrap_or_else(|e| panic!("seed={seed} iter={iter}: parse_entries failed: {e}"));
        let dumped = dump_entries(&parsed_1)
            .unwrap_or_else(|e| panic!("seed={seed} iter={iter}: dump_entries failed: {e}"));
        let parsed_2 = parse_entries(&dumped)
            .unwrap_or_else(|e| panic!("seed={seed} iter={iter}: re-parse failed: {e}"));

        assert_eq!(parsed_1.len(), parsed_2.len(), "seed={seed} iter={iter}");
        for (a, b) in parsed_1.iter().zip(parsed_2.iter()) {
            assert_eq!(a.id, b.id, "seed={seed} iter={iter}");
            assert_eq!(a.name, b.name, "seed={seed} iter={iter}");
            assert_eq!(a.disabled, b.disabled, "seed={seed} iter={iter}");
            assert_eq!(a.config, b.config, "seed={seed} iter={iter}");
            assert_eq!(a.inject, b.inject, "seed={seed} iter={iter}");
        }
    }
}
