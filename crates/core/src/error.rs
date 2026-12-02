//! 平台统一结构化错误分类与转换（ADR 0003 / ADR 0004 / ADR 0009）。
//!
//! `ErrorPayload` 来自 Tier-0 `rust-cordis-abi` 的纯数据子集（`default-features = false`，
//! 零 FFI、零 `unsafe`、仅依赖 `serde_json`），使 `cordis_core::ErrorPayload` 与
//! `cordis_abi::ErrorPayload` 具有完全相同的 `TypeId`，避免双结构体分裂与转换胶水。

use std::borrow::Cow;

pub use cordis_abi_error::ErrorPayload;

/// 沿 `std::error::Error::source()` 链提取稳定的机器可读错误码。
///
/// 识别顺序：
/// 1. [`ErrorPayload`]（`code` 非空且不为 `"unknown"` 时原样透传；否则继续沿链查找或回落 `fallback`）；
/// 2. [`crate::StreamError`]（`cordis.stream.*`）；
/// 3. [`crate::MethodUnauthorized`]（`"host_unauthorized"`）；
/// 4. [`crate::ResolveError`]（`"resolve_failed"`）；
/// 5. [`crate::IfaceVersionMismatch`]（`"iface_version_mismatch"`）；
/// 6. [`crate::ValidationError`]（`"invalid_config"`）。
///
/// 全链均无结构化码时返回 `fallback`（例如 `"iface_error"` / `"stream_failed"`）。
pub fn classify_error_code<'a>(
    err: &'a (dyn std::error::Error + 'static),
    fallback: &'a str,
) -> Cow<'a, str> {
    let mut current: Option<&'a (dyn std::error::Error + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(payload) = node.downcast_ref::<ErrorPayload>() {
            if !payload.code.is_empty() && payload.code != "unknown" {
                return Cow::Borrowed(payload.code.as_str());
            }
        }
        if let Some(stream_err) = node.downcast_ref::<crate::StreamError>() {
            return Cow::Borrowed(stream_err.code());
        }
        if node.downcast_ref::<crate::MethodUnauthorized>().is_some() {
            return Cow::Borrowed("host_unauthorized");
        }
        if node.downcast_ref::<crate::ResolveError>().is_some() {
            return Cow::Borrowed("resolve_failed");
        }
        if node.downcast_ref::<crate::IfaceVersionMismatch>().is_some() {
            return Cow::Borrowed("iface_version_mismatch");
        }
        if node.downcast_ref::<crate::ValidationError>().is_some() {
            return Cow::Borrowed("invalid_config");
        }
        current = node.source();
    }
    Cow::Borrowed(fallback)
}

/// 将任意内核/插件错误统一转换为 ADR 0004 [`ErrorPayload`]。
///
/// 沿 `source()` 链查找最内层的结构化载体，同时保留最外层的可读错误消息（`err.to_string()`），
/// 供跨 ABI 传输（`cordis-host::ffi_buf::payload_of`）与上层编排消费复用。
pub fn to_error_payload(err: &(dyn std::error::Error + 'static)) -> ErrorPayload {
    let outer_message = err.to_string();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(payload) = node.downcast_ref::<ErrorPayload>() {
            let mut out = payload.clone();
            out.error = outer_message;
            return out;
        }
        if node.downcast_ref::<crate::MethodUnauthorized>().is_some() {
            return ErrorPayload::new(outer_message)
                .with_code("host_unauthorized")
                .with_category("authorization")
                .with_certainty("not_executed");
        }
        if let Some(stream_err) = node.downcast_ref::<crate::StreamError>() {
            let certainty = match stream_err.kind {
                crate::StreamErrorKind::LifecycleUnavailable => "not_executed",
                _ => "unknown",
            };
            return ErrorPayload::new(outer_message)
                .with_code(stream_err.code())
                .with_category(stream_err.category())
                .with_certainty(certainty)
                .with_retry("unknown");
        }
        if node.downcast_ref::<crate::ResolveError>().is_some() {
            return ErrorPayload::new(outer_message)
                .with_code("resolve_failed")
                .with_category("resolve")
                .with_certainty("not_executed");
        }
        if node.downcast_ref::<crate::IfaceVersionMismatch>().is_some() {
            return ErrorPayload::new(outer_message)
                .with_code("iface_version_mismatch")
                .with_category("protocol")
                .with_certainty("not_executed");
        }
        if node.downcast_ref::<crate::ValidationError>().is_some() {
            return ErrorPayload::new(outer_message)
                .with_code("invalid_config")
                .with_category("protocol")
                .with_certainty("not_executed");
        }
        current = node.source();
    }
    ErrorPayload::new(outer_message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fmt;

    #[derive(Debug)]
    struct WrappedError {
        msg: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    }

    impl fmt::Display for WrappedError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.msg)
        }
    }

    impl std::error::Error for WrappedError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.source.as_ref())
        }
    }

    #[test]
    fn classifies_direct_and_chained_error_payloads() {
        let payload = ErrorPayload::new("rate limited")
            .with_code("provider.rate_limited")
            .with_category("business")
            .with_certainty("not_executed")
            .with_retry("safe")
            .with_detail(json!({"retry_after_ms": 5000}));
        assert_eq!(
            classify_error_code(&payload, "iface_error"),
            "provider.rate_limited"
        );

        let wrapped = WrappedError {
            msg: "engine call failed: rate limited".to_string(),
            source: Box::new(payload.clone()),
        };
        assert_eq!(
            classify_error_code(&wrapped, "iface_error"),
            "provider.rate_limited"
        );
        let converted = to_error_payload(&wrapped);
        assert_eq!(converted.error, "engine call failed: rate limited");
        assert_eq!(converted.code, "provider.rate_limited");
        assert_eq!(converted.category, "business");
        assert_eq!(converted.certainty, "not_executed");
        assert_eq!(converted.retry, "safe");
        assert_eq!(converted.detail, json!({"retry_after_ms": 5000}));
    }

    #[test]
    fn unknown_error_payload_code_falls_back_to_context_default() {
        let unknown = ErrorPayload::new("plain boom");
        assert_eq!(unknown.code, "unknown");
        assert_eq!(classify_error_code(&unknown, "iface_error"), "iface_error");
        assert_eq!(
            classify_error_code(&unknown, "stream_failed"),
            "stream_failed"
        );
    }

    #[test]
    fn classifies_builtin_kernel_errors() {
        let resolve = crate::ResolveError::NoInject("tools@1".into());
        assert_eq!(
            classify_error_code(&resolve, "iface_error"),
            "resolve_failed"
        );
        let payload = to_error_payload(&resolve);
        assert_eq!(payload.code, "resolve_failed");
        assert_eq!(payload.category, "resolve");
        assert_eq!(payload.certainty, "not_executed");

        let mismatch = crate::IfaceVersionMismatch {
            service: "tools@1".into(),
            requested: 2,
            offered: 1,
        };
        assert_eq!(
            classify_error_code(&mismatch, "iface_error"),
            "iface_version_mismatch"
        );
        assert_eq!(to_error_payload(&mismatch).certainty, "not_executed");
    }
}
