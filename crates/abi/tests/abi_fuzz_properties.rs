use cordis_abi::ErrorPayload;
use serde_json::{json, Value};

struct Rng(u64);

impl Rng {
    fn from_env() -> (Self, u64) {
        let seed = std::env::var("CORDIS_PROP_SEED")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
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

    fn gen_str(&mut self, max_len: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'z', '0', '9', '_', '.', '-', '/', ' ', '"', '\\', '\n', '\t', '{', '}', '[', ']',
            ':', '中', '文', '测', '试', '🚀', '\u{0007}',
        ];
        let len = self.gen_range(max_len + 1);
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let ch = ALPHABET[self.gen_range(ALPHABET.len())];
            s.push(ch);
        }
        s
    }

    fn gen_json_value(&mut self, depth: usize) -> Value {
        if depth == 0 {
            return match self.gen_range(4) {
                0 => Value::Null,
                1 => Value::Bool(self.gen_bool()),
                2 => json!(self.next_u64() as i64),
                _ => Value::String(self.gen_str(16)),
            };
        }
        match self.gen_range(6) {
            0 => Value::Null,
            1 => Value::Bool(self.gen_bool()),
            2 => json!((self.next_u64() as i32)),
            3 => Value::String(self.gen_str(16)),
            4 => {
                let n = self.gen_range(4);
                Value::Array((0..n).map(|_| self.gen_json_value(depth - 1)).collect())
            }
            _ => {
                let n = self.gen_range(4);
                let mut map = serde_json::Map::new();
                for _ in 0..n {
                    map.insert(self.gen_str(8), self.gen_json_value(depth - 1));
                }
                Value::Object(map)
            }
        }
    }
}

fn iters(default_iters: usize) -> usize {
    if cfg!(miri) {
        return default_iters.min(48);
    }
    std::env::var("CORDIS_PROP_ITERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default_iters)
}

#[test]
fn prop_error_payload_json_roundtrip_and_adversarial_decode() {
    let (mut rng, seed) = Rng::from_env();
    let n = iters(500);

    for iter in 0..n {
        let payload = ErrorPayload::new(rng.gen_str(48))
            .with_code(rng.gen_str(24))
            .with_category(rng.gen_str(16))
            .with_certainty(rng.gen_str(16))
            .with_retry(rng.gen_str(16))
            .with_detail(rng.gen_json_value(2));
        let wire = payload.to_json();
        let decoded = ErrorPayload::from_json(&wire).unwrap_or_else(|| {
            panic!("seed={seed} iter={iter}: roundtrip failed for {wire}");
        });
        assert_eq!(decoded, payload, "seed={seed} iter={iter}");

        // Adversarial JSON inputs must never panic; missing/non-string `error` must return None.
        let bad = match rng.gen_range(5) {
            0 => rng.gen_str(40),
            1 => json!({ "code": "x", "category": "y" }).to_string(),
            2 => json!({ "error": 123, "code": "x" }).to_string(),
            3 => json!([1, 2, "error"]).to_string(),
            _ => {
                let cut = rng.gen_range(wire.len().max(1));
                let mut safe_cut = cut.min(wire.len());
                while safe_cut > 0 && !wire.is_char_boundary(safe_cut) {
                    safe_cut -= 1;
                }
                wire[..safe_cut].to_string()
            }
        };
        let _ = ErrorPayload::from_json(&bad);

        // Partial object with valid `error` string must default omitted metadata to "unknown".
        let msg = rng.gen_str(20);
        let minimal = json!({ "error": msg.clone() }).to_string();
        let parsed = ErrorPayload::from_json(&minimal).expect("minimal error payload");
        assert_eq!(parsed.error, msg, "seed={seed} iter={iter}");
        assert_eq!(parsed.code, "unknown", "seed={seed} iter={iter}");
        assert_eq!(parsed.category, "unknown", "seed={seed} iter={iter}");
        assert_eq!(parsed.certainty, "unknown", "seed={seed} iter={iter}");
        assert_eq!(parsed.retry, "unknown", "seed={seed} iter={iter}");
        assert_eq!(parsed.detail, Value::Null, "seed={seed} iter={iter}");
    }
}

#[cfg(feature = "ffi")]
#[test]
fn prop_blob_and_out_write_bounds_and_canary_safety() {
    use cordis_abi::{Blob, Out, STATUS_ERR, STATUS_OK, STATUS_TOO_SMALL};

    let (mut rng, seed) = Rng::from_env();
    let n = iters(500);

    for iter in 0..n {
        let payload_len = rng.gen_range(256);
        let cap = rng.gen_range(256);
        let payload: Vec<u8> = (0..payload_len).map(|_| rng.next_u64() as u8).collect();

        const CANARY_LEN: usize = 16;
        const CANARY_BYTE: u8 = 0xA5;
        let mut buf = vec![CANARY_BYTE; cap + CANARY_LEN];
        let mut out = Out {
            ptr: buf.as_mut_ptr(),
            cap,
            len: usize::MAX,
        };

        let status = unsafe { out.write(&payload) };
        if payload_len <= cap {
            assert_eq!(status, STATUS_OK, "seed={seed} iter={iter}");
            assert_eq!(out.len, payload_len, "seed={seed} iter={iter}");
            assert_eq!(
                &buf[..payload_len],
                payload.as_slice(),
                "seed={seed} iter={iter}"
            );
        } else {
            assert_eq!(status, STATUS_TOO_SMALL, "seed={seed} iter={iter}");
            assert_eq!(out.len, payload_len, "seed={seed} iter={iter}");
            assert!(
                buf[..cap].iter().all(|&b| b == CANARY_BYTE),
                "seed={seed} iter={iter}: buffer modified on TOO_SMALL"
            );
        }
        assert!(
            buf[cap..].iter().all(|&b| b == CANARY_BYTE),
            "seed={seed} iter={iter}: trailing canary overwritten"
        );

        // Null pointer with non-empty payload or cap > isize::MAX must return STATUS_ERR.
        let mut null_out = Out {
            ptr: std::ptr::null_mut(),
            cap: 32,
            len: 0,
        };
        let expected_null_status = if payload.is_empty() {
            STATUS_OK
        } else {
            STATUS_ERR
        };
        assert_eq!(
            unsafe { null_out.write(&payload) },
            expected_null_status,
            "seed={seed} iter={iter}"
        );

        let mut huge_cap_out = Out {
            ptr: buf.as_mut_ptr(),
            cap: (isize::MAX as usize).saturating_add(1),
            len: 0,
        };
        assert_eq!(
            unsafe { huge_cap_out.write(&payload) },
            STATUS_ERR,
            "seed={seed} iter={iter}"
        );

        // Blob::try_as_bytes & try_as_str adversarial checks.
        let bad_null_blob = Blob {
            ptr: std::ptr::null(),
            len: 1 + rng.gen_range(1024),
        };
        assert!(unsafe { bad_null_blob.try_as_bytes() }.is_err());

        let bad_len_blob = Blob {
            ptr: buf.as_ptr(),
            len: (isize::MAX as usize).saturating_add(1),
        };
        assert!(unsafe { bad_len_blob.try_as_bytes() }.is_err());

        let invalid_utf8 = [0xFFu8, 0xFE, (rng.next_u64() as u8) | 0x80];
        let utf8_blob = Blob::new(&invalid_utf8);
        assert!(unsafe { utf8_blob.try_as_str() }.is_err());
    }
}

#[cfg(feature = "ffi")]
#[test]
fn prop_host_api_and_plugin_desc_field_at_size_gate_and_overflow() {
    use cordis_abi::{Blob, HostApi, Out, PluginDesc};

    unsafe extern "C" fn dummy_attach(_host: *const HostApi) {}
    unsafe extern "C" fn dummy_call(
        _ctx: u64,
        _op: u32,
        _a: Blob,
        _b: Blob,
        _out: *mut Out,
    ) -> i32 {
        0
    }

    let (mut rng, seed) = Rng::from_env();
    let n = iters(500);

    let host_full = std::mem::size_of::<HostApi>();
    let desc_full = std::mem::size_of::<PluginDesc>();
    let u32_size = std::mem::size_of::<u32>();
    type AttachFn = unsafe extern "C" fn(*const HostApi);
    type CallFn = unsafe extern "C" fn(u64, u32, Blob, Blob, *mut Out) -> i32;
    let attach_off = std::mem::offset_of!(PluginDesc, attach);
    let attach_end = attach_off + std::mem::size_of::<AttachFn>();
    let call_off = std::mem::offset_of!(PluginDesc, call);
    let call_end = call_off + std::mem::size_of::<CallFn>();

    for iter in 0..n {
        let host_declared = rng.gen_range(host_full + 1).min(host_full);
        let host = HostApi {
            abi_version: 1,
            size: host_declared as u32,
            ..Default::default()
        };

        let desc_declared = rng.gen_range(desc_full + 1).min(desc_full);
        let desc = PluginDesc {
            abi_version: 1,
            size: desc_declared as u32,
            id: Blob::EMPTY,
            inject: Blob::EMPTY,
            schema: Blob::EMPTY,
            attach: dummy_attach,
            call: dummy_call,
            provision: Blob::EMPTY,
            error_format: 1,
            tail_reserved: 0,
        };

        let offset = match rng.gen_range(6) {
            0 => usize::MAX,
            1 => usize::MAX - 2,
            2 => std::mem::offset_of!(HostApi, error_format),
            3 => std::mem::offset_of!(PluginDesc, error_format),
            _ => rng.gen_range(host_full.max(desc_full) + 8),
        };

        let host_got = unsafe { host.field_at::<u32>(offset) };
        let host_expected = offset
            .checked_add(u32_size)
            .is_some_and(|end| host_declared >= end);
        assert_eq!(host_got.is_some(), host_expected, "seed={seed} iter={iter}");

        // Avoid reading partial bytes of function pointers (`attach`/`call`) as `u32`,
        // which Miri rejects as partial-pointer provenance reads. Instead test those
        // pointer fields with their exact function-pointer types below.
        let overlaps_fn_ptr = offset.checked_add(u32_size).is_some_and(|end| {
            (offset < attach_end && end > attach_off) || (offset < call_end && end > call_off)
        });
        if !overlaps_fn_ptr {
            let desc_got = unsafe { PluginDesc::field_at::<u32>(&desc, offset) };
            let desc_expected = offset
                .checked_add(u32_size)
                .is_some_and(|end| desc_declared >= end);
            assert_eq!(desc_got.is_some(), desc_expected, "seed={seed} iter={iter}");
        }

        let attach_got = unsafe { PluginDesc::field_at::<AttachFn>(&desc, attach_off) };
        assert_eq!(
            attach_got.is_some(),
            desc_declared >= attach_end,
            "seed={seed} iter={iter} attach_off={attach_off}"
        );
        let call_got = unsafe { PluginDesc::field_at::<CallFn>(&desc, call_off) };
        assert_eq!(
            call_got.is_some(),
            desc_declared >= call_end,
            "seed={seed} iter={iter} call_off={call_off}"
        );
    }
    assert!(unsafe { PluginDesc::field_at::<u32>(std::ptr::null(), 0) }.is_none());
}
