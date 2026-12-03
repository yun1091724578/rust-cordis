//! `#[cordis::service]` / `#[cordis::service_impl]`（M6，D2）。
//!
//! # 脱糖与控制面透传
//! 1. `async fn` 不是 `dyn` 兼容的 ⇒ 脱糖成 `fn m<'a>(&'a self, …) -> ServiceFuture<'a, …>`
//!    （借用盒：`dyn_value.rs` 的 `BoxFuture` 是 `'static` 的，装不下借用 `&self` 的 future）；
//! 2. `dyn Trait` 要 `Send + Sync` ⇒ **重写 trait 头**，补上这两个超 trait；
//! 3. `Dyn::new(Arc<dyn T>)` 会得到 `Arc<Arc<dyn T>>` ⇒ 值形态是 `Iface<dyn T>`（内核侧，M6）；
//! 4. 支持按值声明 `CallContext`（或 `#[ctx]` 标注别名）、`#[stream]` + `StreamSink`（或 `#[sink]`
//!    标注别名），以及 `trace_native_calls = true` / `stream_window = N`。
//!    - 控制参数按**精确语法路径**识别（`CallContext` / `cordis::CallContext` / `cordis::core::CallContext`
//!      等；`StreamSink` / `cordis::core::StreamSink` 等，不含 `cordis::StreamSink`），类型别名必须加
//!      `#[ctx]` / `#[sink]`；用户自定义 JSON 参数应避免使用裸名 `CallContext` / `StreamSink`；
//!    - `ExternService::is_async_stream()` 是**服务级**布尔值：trait 中只要存在至少一个生效的
//!      `#[stream]` 方法，整个适配器都返回 `true`，同一服务上的普通方法经 `call_iface_stream`
//!      调用时也会先要求 Tokio 运行时与活跃 fiber（否则返回 `LifecycleUnavailable`）；
//!    - `#[stream]` 方法返回 `Ok(())` 后宏不自动调用 `sink.close()`（避免抢先关闭已移交后台任务的
//!      `sink`），若未显式 `close()`，全部发送端句柄释放后消费者同样读到 `Ok(None)`。
//!
//! # 编译期拒绝的事（不静默降级）
//! 非 `async fn`、接收者不是 `&self`、方法泛型、trait/impl 带泛型参数、`&CallContext`/`&StreamSink`、
//! 重复 `CallContext`/`StreamSink`、`#[stream]` 与 `StreamSink` 不匹配、`stream_window = 0`——一律报错。
//! "参数/返回值必须能走 JSON"由生成的适配器在编译期兜住（`DeserializeOwned` / `Serialize`
//! 的 bound 会在展开处点出类型名）。

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    spanned::Spanned, Attribute, FnArg, Ident, ItemImpl, ItemTrait, Meta, Pat, PatType, ReturnType,
    TraitItem, Type,
};

use crate::attr;

pub fn service(args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let item: ItemTrait = syn::parse2(item)?;
    let parsed_args = parse_args(args, &item.ident)?;
    expand_service(item, parsed_args)
}

pub fn service_impl(args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    attr::expect_empty(args, "cordis::service_impl")?;
    expand_impl(syn::parse2(item)?)
}

// ------------------------------------------------------------------ 参数

struct ServiceArgs {
    name: String,
    version: u32,
    trace_native_calls: bool,
    stream_window: Option<usize>,
}

fn parse_args(args: TokenStream, ident: &Ident) -> syn::Result<ServiceArgs> {
    let mut name = attr::snake_case(ident);
    let mut version = 1;
    let mut trace_native_calls = false;
    let mut stream_window = None;
    for meta in attr::metas(args)? {
        match &meta {
            Meta::NameValue(pair) if pair.path.is_ident("name") => name = attr::string_value(pair)?,
            Meta::NameValue(pair) if pair.path.is_ident("version") => {
                version = attr::u32_value(pair)?
            }
            Meta::NameValue(pair) if pair.path.is_ident("trace_native_calls") => {
                trace_native_calls = attr::bool_value(pair)?
            }
            Meta::NameValue(pair) if pair.path.is_ident("stream_window") => {
                let w = attr::usize_value(pair)?;
                if w == 0 {
                    return Err(syn::Error::new_spanned(
                        pair,
                        "`stream_window` 必须大于 0",
                    ));
                }
                stream_window = Some(w);
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "只认 `name = \"…\"`、`version = 1`、`trace_native_calls = true|false` 与 `stream_window = 16` 四个参数",
                ))
            }
        }
    }
    Ok(ServiceArgs {
        name,
        version,
        trace_native_calls,
        stream_window,
    })
}

// ------------------------------------------------------------------ 类型与参数分类

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    CallContext,
    StreamSink,
    Arg,
}

#[derive(Clone)]
struct Param {
    attrs: Vec<Attribute>,
    is_mut: bool,
    ident: Ident,
    ty: Type,
    kind: ParamKind,
}

fn is_known_type_path(ty: &Type, exact_paths: &[&[&str]]) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };
    if type_path.qself.is_some() {
        return false;
    }
    let segments: Vec<&syn::PathSegment> = type_path.path.segments.iter().collect();
    if segments
        .iter()
        .any(|seg| !matches!(seg.arguments, syn::PathArguments::None))
    {
        return false;
    }
    let names: Vec<String> = segments.iter().map(|seg| seg.ident.to_string()).collect();
    exact_paths.iter().any(|expected| {
        names.len() == expected.len() && names.iter().zip(*expected).all(|(a, b)| a == b)
    })
}

fn cfg_attrs(attrs: &[Attribute]) -> Vec<&Attribute> {
    attrs.iter().filter(|a| a.path().is_ident("cfg")).collect()
}

fn is_call_context_type(ty: &Type) -> bool {
    is_known_type_path(
        ty,
        &[
            &["CallContext"],
            &["core", "CallContext"],
            &["cordis", "CallContext"],
            &["cordis", "core", "CallContext"],
            &["cordis_core", "CallContext"],
            &["rust_cordis_core", "CallContext"],
        ],
    )
}

fn is_stream_sink_type(ty: &Type) -> bool {
    is_known_type_path(
        ty,
        &[
            &["StreamSink"],
            &["core", "StreamSink"],
            &["cordis", "core", "StreamSink"],
            &["cordis_core", "StreamSink"],
            &["rust_cordis_core", "StreamSink"],
        ],
    )
}

fn strip_method_stream_attr(attrs: &[Attribute]) -> syn::Result<(bool, Vec<Attribute>)> {
    let mut is_stream = false;
    let mut kept = Vec::with_capacity(attrs.len());
    for a in attrs {
        if a.path().is_ident("stream") {
            if !matches!(a.meta, Meta::Path(_)) {
                return Err(syn::Error::new_spanned(
                    a,
                    "`#[stream]` 不接受参数（请直接写 `#[stream]`）",
                ));
            }
            if is_stream {
                return Err(syn::Error::new_spanned(a, "重复的 `#[stream]` 属性"));
            }
            is_stream = true;
        } else {
            kept.push(a.clone());
        }
    }
    Ok((is_stream, kept))
}

fn strip_param_helper_attrs(attrs: &[Attribute]) -> syn::Result<(bool, bool, Vec<Attribute>)> {
    let mut has_ctx = false;
    let mut has_sink = false;
    let mut kept = Vec::with_capacity(attrs.len());
    for a in attrs {
        if a.path().is_ident("ctx") {
            if !matches!(a.meta, Meta::Path(_)) {
                return Err(syn::Error::new_spanned(a, "`#[ctx]` 不接受参数"));
            }
            if has_ctx {
                return Err(syn::Error::new_spanned(a, "重复的 `#[ctx]` 属性"));
            }
            has_ctx = true;
        } else if a.path().is_ident("sink") {
            if !matches!(a.meta, Meta::Path(_)) {
                return Err(syn::Error::new_spanned(a, "`#[sink]` 不接受参数"));
            }
            if has_sink {
                return Err(syn::Error::new_spanned(a, "重复的 `#[sink]` 属性"));
            }
            has_sink = true;
        } else {
            kept.push(a.clone());
        }
    }
    if has_ctx && has_sink {
        return Err(syn::Error::new_spanned(
            &attrs[0],
            "同一个参数不能同时标注 `#[ctx]` 与 `#[sink]`",
        ));
    }
    Ok((has_ctx, has_sink, kept))
}

// ------------------------------------------------------------------ 方法

/// 一个服务方法的声明面（trait 侧与 impl 侧共用同一套规则）。
#[derive(Clone)]
struct Method {
    attrs: Vec<Attribute>,
    is_stream: bool,
    ident: Ident,
    params: Vec<Param>,
    /// 返回类型**原样**（`Result<T, E>`）。
    output: Type,
}

impl Method {
    fn parse(
        fn_attrs: &[Attribute],
        sig: &syn::Signature,
        validate_service_rules: bool,
    ) -> syn::Result<Method> {
        let span = sig.span();
        if sig.asyncness.is_none() {
            return Err(syn::Error::new(
                span,
                format!(
                    "服务方法 `{}` 必须是 `async fn`（跨 ABI 的调用点只能 await）",
                    sig.ident
                ),
            ));
        }
        if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
            return Err(syn::Error::new(
                span,
                "服务方法不能有泛型参数或 where 子句（trait 必须 object-safe）",
            ));
        }
        let (is_stream, attrs) = strip_method_stream_attr(fn_attrs)?;

        let mut inputs = sig.inputs.iter();
        match inputs.next() {
            Some(FnArg::Receiver(receiver)) => {
                if !matches!(receiver.kind, syn::ReceiverKind::Reference(_, None, None)) {
                    return Err(syn::Error::new_spanned(
                        receiver,
                        "服务方法的接收者必须是 `&self`（服务对象跨 fiber 共享，不能独占、也不加生命周期）",
                    ));
                }
            }
            Some(other) => {
                return Err(syn::Error::new_spanned(
                    other,
                    format!("服务方法 `{}` 的第一个参数必须是 `&self`", sig.ident),
                ))
            }
            None => {
                return Err(syn::Error::new(
                    span,
                    format!("服务方法 `{}` 缺少 `&self` 接收者", sig.ident),
                ))
            }
        }

        let mut params = Vec::new();
        let mut ctx_count = 0usize;
        let mut sink_count = 0usize;
        for input in inputs {
            let FnArg::Typed(PatType {
                attrs: pat_attrs,
                pat,
                ty,
                ..
            }) = input
            else {
                return Err(syn::Error::new_spanned(
                    input,
                    "服务方法只能有一个 `&self` 接收者",
                ));
            };
            let Pat::Ident(pattern) = &**pat else {
                return Err(syn::Error::new_spanned(
                    pat,
                    "服务方法的参数必须是简单名字（`who: String`），不能是解构/通配模式",
                ));
            };
            if pattern.by_ref.is_some() || pattern.subpat.is_some() {
                return Err(syn::Error::new_spanned(
                    pattern,
                    "服务方法的参数不能使用 `ref` 或 `@` 子模式",
                ));
            }

            let (has_ctx, has_sink, kept_param_attrs) = strip_param_helper_attrs(pat_attrs)?;

            if let Type::Reference(r) = &**ty {
                if has_ctx || is_call_context_type(&r.elem) {
                    return Err(syn::Error::new_spanned(
                        ty,
                        "`CallContext` 必须按值传递（请写 `ctx: CallContext`，不要写 `&CallContext`）",
                    ));
                }
                if has_sink || is_stream_sink_type(&r.elem) {
                    return Err(syn::Error::new_spanned(
                        ty,
                        "`StreamSink` 必须按值传递（请写 `sink: StreamSink`，不要写 `&StreamSink`）",
                    ));
                }
            }

            let kind = if has_ctx || is_call_context_type(ty) {
                ctx_count += 1;
                ParamKind::CallContext
            } else if has_sink || is_stream_sink_type(ty) {
                sink_count += 1;
                ParamKind::StreamSink
            } else {
                ParamKind::Arg
            };

            params.push(Param {
                attrs: kept_param_attrs,
                is_mut: pattern.mutability.is_some(),
                ident: pattern.ident.clone(),
                ty: (**ty).clone(),
                kind,
            });
        }

        if validate_service_rules {
            if ctx_count > 1 {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "服务方法 `{}` 至多只能声明一个 `CallContext` 参数",
                        sig.ident
                    ),
                ));
            }
            if sink_count > 1 {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "服务方法 `{}` 至多只能声明一个 `StreamSink` 参数",
                        sig.ident
                    ),
                ));
            }
            if is_stream && sink_count != 1 {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "`#[stream]` 方法 `{}` 必须声明恰好一个 `StreamSink` 参数（或用 `#[sink]` 标注类型别名）",
                        sig.ident
                    ),
                ));
            }
            if !is_stream && sink_count > 0 {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "服务方法 `{}` 声明了 `StreamSink` 参数，请在方法上标注 `#[stream]`",
                        sig.ident
                    ),
                ));
            }
        }

        let ReturnType::Type(_, output) = &sig.output else {
            return Err(syn::Error::new(
                span,
                format!(
                    "服务方法 `{}` 必须声明返回类型，且是 `Result<T, E>`（`E` 要能 `Display`）",
                    sig.ident
                ),
            ));
        };
        Ok(Method {
            attrs,
            is_stream,
            ident: sig.ident.clone(),
            params,
            output: (**output).clone(),
        })
    }

    /// 脱糖后的签名（trait 声明与 impl 定义必须逐字一致，否则 impl 对不上 trait）。
    fn signature(&self, allow_mut: bool) -> TokenStream {
        let Method {
            ident,
            params,
            output,
            ..
        } = self;
        let rendered_params = params.iter().map(|p| {
            let param_attrs = &p.attrs;
            let name = &p.ident;
            let ty = &p.ty;
            if allow_mut && p.is_mut {
                quote!(#(#param_attrs)* mut #name: #ty)
            } else {
                quote!(#(#param_attrs)* #name: #ty)
            }
        });
        quote! {
            fn #ident<'async_trait>(&'async_trait self, #(#rendered_params),*)
                -> ::cordis::core::ServiceFuture<'async_trait, #output>
        }
    }
}

fn convert_service_error_expr(companion: &Ident) -> TokenStream {
    quote! {
        {
            use ::cordis::typed::service::{
                ErrorAdapter, IntoServiceDisplayError, IntoServiceErrorPayload,
                IntoServiceStdError,
            };
            // 三档 autoref 专化均采用 `&self`，接收者依次为 `&&&A`（ErrorPayload / Error）、
            // `&&A`（std::error::Error）、`&A`（Display），因此调用端必须从 `&&&` 起步逐层解引用。
            (&&&ErrorAdapter::new(err))
                .convert_service_error(#companion::NAME, method.as_str())
        }
    }
}

fn build_open_and_takes(
    companion: &Ident,
    method: &Method,
) -> (TokenStream, Vec<TokenStream>, Vec<TokenStream>) {
    let json_args: Vec<&Param> = method
        .params
        .iter()
        .filter(|p| p.kind == ParamKind::Arg)
        .collect();
    let arity = json_args.len();
    let open = if arity == 0 {
        // 零参数方法不开游标：免得生成一个没用的绑定（也会招来 unused 警告）。
        quote!(::cordis::typed::service::open(#companion::NAME, method.as_str(), args, 0)?;)
    } else {
        quote!(let mut envelope = ::cordis::typed::service::open(#companion::NAME, method.as_str(), args, #arity)?;)
    };
    let takes: Vec<TokenStream> = json_args
        .iter()
        .enumerate()
        .map(|(index, param)| {
            let bind = format_ident!("a{index}");
            let arg_type = &param.ty;
            let raw_name = param.ident.to_string();
            let arg_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
            quote!(let #bind: #arg_type = envelope.take::<#arg_type>(#arg_name)?;)
        })
        .collect();

    let mut next_arg_idx = 0usize;
    let call_args: Vec<TokenStream> = method
        .params
        .iter()
        .map(|param| match param.kind {
            ParamKind::CallContext => quote!(call_ctx),
            ParamKind::StreamSink => quote!(sink),
            ParamKind::Arg => {
                let bind = format_ident!("a{next_arg_idx}");
                next_arg_idx += 1;
                quote!(#bind)
            }
        })
        .collect();

    (open, takes, call_args)
}

// ------------------------------------------------------------------ trait 侧

fn expand_service(item: ItemTrait, service_args: ServiceArgs) -> syn::Result<TokenStream> {
    if item.unsafety.is_some() {
        return Err(syn::Error::new_spanned(
            item.unsafety,
            "服务 trait 不能声明为 `unsafe`",
        ));
    }
    if !item.generics.params.is_empty() || item.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &item.generics,
            "服务 trait 不能有泛型参数或 where 子句（注册键是具体类型，`dyn Trait` 也要求它具体）",
        ));
    }
    let trait_ident = item.ident.clone();
    let companion = format_ident!("{}Service", trait_ident);
    let adapter = format_ident!("{}JsonAdapter", trait_ident);
    let name = service_args.name;
    let version = service_args.version;
    let key = format!("{name}@{version}");
    let vis = item.vis.clone();

    let mut methods: Vec<Method> = Vec::new();
    let mut emitted: Vec<TokenStream> = Vec::new();
    for entry in &item.items {
        match entry {
            TraitItem::Fn(function) => {
                let method = Method::parse(&function.attrs, &function.sig, true)?;
                let attrs = &method.attrs;
                emitted.push(match &function.default {
                    // trait 里的默认实现同样脱糖：否则默认方法借不到 `&self`。
                    Some(body) => {
                        let signature = method.signature(true);
                        quote! {
                            #(#attrs)*
                            #signature {
                                ::std::boxed::Box::pin(async move #body)
                            }
                        }
                    }
                    None => {
                        let signature = method.signature(false);
                        quote!(#(#attrs)* #signature;)
                    }
                });
                methods.push(method);
            }
            other => emitted.push(quote!(#other)),
        }
    }

    // trait 头：补 `Send + Sync`（`dyn Trait` 要跨线程派发、还要能进 `Dyn`）。
    let mut bounds: Vec<TokenStream> = item
        .supertraits
        .iter()
        .map(|bound| quote!(#bound))
        .collect();
    let declared = |wanted: &str| {
        item.supertraits.iter().any(|existing| match existing {
            syn::TypeParamBound::Trait(trait_bound) => trait_bound.path.is_ident(wanted),
            _ => false,
        })
    };
    if !declared("Send") {
        bounds.push(quote!(::core::marker::Send));
    }
    if !declared("Sync") {
        bounds.push(quote!(::core::marker::Sync));
    }

    let attrs = &item.attrs;
    let method_entries: Vec<TokenStream> = methods
        .iter()
        .map(|method| {
            let raw_name = method.ident.to_string();
            let method_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
            let cfgs = cfg_attrs(&method.attrs);
            quote! {
                #(#cfgs)*
                #method_name
            }
        })
        .collect();

    let err_convert = convert_service_error_expr(&companion);
    let arms = methods.iter().map(|method| {
        let raw_name = method.ident.to_string();
        let method_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
        let cfgs = cfg_attrs(&method.attrs);
        if method.is_stream {
            quote! {
                #(#cfgs)*
                #method_name => {
                    ::core::result::Result::Err(::cordis::typed::service::stream_only_method(
                        #companion::NAME,
                        method.as_str(),
                    ))
                }
            }
        } else {
            let (open, takes, call_args) = build_open_and_takes(&companion, method);
            let call = &method.ident;
            quote! {
                #(#cfgs)*
                #method_name => {
                    #open
                    #(#takes)*
                    let value = inner.#call(#(#call_args),*)
                        .await
                        .map_err(|err| #err_convert)?;
                    ::cordis::typed::service::reply(#companion::NAME, method.as_str(), value)
                }
            }
        }
    });

    let has_method_arms = methods.iter().map(|method| {
        let raw_name = method.ident.to_string();
        let method_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
        let cfgs = cfg_attrs(&method.attrs);
        quote! {
            #(#cfgs)*
            #method_name => true,
        }
    });
    let has_method_body = if methods.is_empty() {
        quote!(false)
    } else {
        quote! {
            match method {
                #(#has_method_arms)*
                _ => false,
            }
        }
    };

    let stream_window_method = service_args.stream_window.map(|w| {
        quote! {
            fn stream_window(&self) -> usize {
                #w
            }
        }
    });
    let trace_native_method = if service_args.trace_native_calls {
        Some(quote! {
            fn trace_native_calls(&self) -> bool {
                true
            }
        })
    } else {
        None
    };

    let stream_methods_impl = if methods.iter().any(|m| m.is_stream) {
        let stream_cfg_flags = methods.iter().filter(|m| m.is_stream).map(|method| {
            let cfgs = cfg_attrs(&method.attrs);
            quote! {
                #(#cfgs)*
                ()
            }
        });
        let stream_arms = methods.iter().filter(|m| m.is_stream).map(|method| {
            let raw_name = method.ident.to_string();
            let method_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
            let cfgs = cfg_attrs(&method.attrs);
            let (open, takes, call_args) = build_open_and_takes(&companion, method);
            let call = &method.ident;
            quote! {
                #(#cfgs)*
                #method_name => {
                    let inner = self.inner.clone();
                    ::std::boxed::Box::pin(async move {
                        let _ = &call_ctx;
                        #open
                        #(#takes)*
                        let (): () = inner.#call(#(#call_args),*)
                            .await
                            .map_err(|err| #err_convert)?;
                        ::core::result::Result::Ok(())
                    })
                }
            }
        });
        Some(quote! {
            fn is_async_stream(&self) -> bool {
                let flags: &[()] = &[#(#stream_cfg_flags),*];
                !flags.is_empty()
            }

            fn call_stream(
                &self,
                call_ctx: ::cordis::core::CallContext,
                method: ::std::string::String,
                args: ::cordis::core::Config,
                sink: ::cordis::core::StreamSink,
            ) -> ::cordis::core::BoxFuture<::cordis::core::Result<()>> {
                match method.as_str() {
                    #(#stream_arms)*
                    _ => ::cordis::typed::service::deliver_single_value_stream(
                        self.call(call_ctx, method, args),
                        sink,
                    ),
                }
            }
        })
    } else {
        None
    };

    Ok(quote! {
        #(#attrs)*
        #vis trait #trait_ident: #(#bounds)+* {
            #(#emitted)*
        }

        /// 由 `#[cordis::service]` 生成的伴生类型：服务的键、访问器与注册入口。
        ///
        /// 名字是 trait 名 + `Service`；与既有类型撞名时改 trait 名即可。
        #vis struct #companion;

        impl #companion {
            /// 服务名（不含版本）。
            pub const NAME: &'static str = #name;
            /// 接口的 major 版本。
            pub const MAJOR: u32 = #version;
            /// 注册键：`<name>@<major>`（§6.6 路线 1）。
            pub const KEY: &'static str = #key;

            /// typed 访问器：**T1 专用**（`TypeId` 不跨编译单元稳定；T2/T3 走 `Ctx::call_iface`）。
            pub fn of(
                ctx: &::cordis::core::Ctx,
            ) -> ::core::result::Result<::std::sync::Arc<dyn #trait_ident>, ::cordis::core::ResolveError> {
                ctx.iface::<dyn #trait_ident>(Self::KEY)
            }

            /// 把一个实现注册成这个服务：typed 面与 JSON 面指向**同一份实现**
            /// （D2 的 T1/T2 规则：一个 key 在实现域内只能有一个实现）。
            pub fn provide<T: #trait_ident + 'static>(
                ctx: &::cordis::core::Ctx,
                value: ::std::sync::Arc<T>,
            ) -> ::cordis::core::Result<::cordis::core::Disposable> {
                let typed: ::std::sync::Arc<dyn #trait_ident> = value;
                let json = Self::adapter(typed.clone());
                ctx.provide(
                    Self::KEY,
                    ::cordis::core::Dyn::new(::cordis::core::Iface::<dyn #trait_ident>(typed))
                        .with_adapter(json),
                )
            }

            /// JSON 面适配器（T2/T3 调用者与 `Ctx::call_iface` 走它）。
            pub fn adapter(
                inner: ::std::sync::Arc<dyn #trait_ident>,
            ) -> ::std::sync::Arc<dyn ::cordis::core::ExternService> {
                ::std::sync::Arc::new(#adapter { inner })
            }
        }

        /// typed 服务的 JSON 面（由 `#[cordis::service]` 生成）。
        ///
        /// 与 typed 面持有**同一个** `Arc`：两条通道打到同一份实现。
        /// 支持按值声明 `CallContext`（或 `#[ctx]` 标注别名）、`#[stream]` + `StreamSink`
        /// （或 `#[sink]` 标注别名），以及 `trace_native_calls = true` / `stream_window = N`。
        struct #adapter {
            inner: ::std::sync::Arc<dyn #trait_ident>,
        }

        impl ::cordis::core::ExternService for #adapter {
            fn service(&self) -> &str {
                #companion::NAME
            }

            fn version(&self) -> u32 {
                #companion::MAJOR
            }

            fn methods(&self) -> ::std::vec::Vec<::std::string::String> {
                let names: &[&str] = &[#(#method_entries),*];
                names.iter().map(|n| (*n).to_string()).collect()
            }

            fn has_method(&self, method: &str) -> bool {
                #has_method_body
            }

            #stream_window_method

            #trace_native_method

            fn call(
                &self,
                call_ctx: ::cordis::core::CallContext,
                method: ::std::string::String,
                args: ::cordis::core::Config,
            ) -> ::cordis::core::BoxFuture<::cordis::core::Result<::cordis::core::Config>> {
                let inner = self.inner.clone();
                ::std::boxed::Box::pin(async move {
                    let _ = &call_ctx;
                    match method.as_str() {
                        #(#arms)*
                        other => ::core::result::Result::Err(::cordis::typed::service::unknown_method(
                            #companion::NAME,
                            other,
                            &[#(#method_entries),*],
                        )),
                    }
                })
            }

            #stream_methods_impl
        }
    })
}

// ------------------------------------------------------------------ impl 侧

fn expand_impl(item: ItemImpl) -> syn::Result<TokenStream> {
    if item.unsafety.is_some() {
        return Err(syn::Error::new_spanned(
            item.unsafety,
            "服务 impl 不能声明为 `unsafe`",
        ));
    }
    let trait_path = item
        .trait_
        .as_ref()
        .ok_or_else(|| syn::Error::new_spanned(&item.self_ty, "只能用在 `impl Trait for Type` 上"))?
        .0
        .clone();
    if !item.generics.params.is_empty() || item.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &item.generics,
            "服务 impl 不能带泛型参数或 where 子句（与 `#[cordis::service]` 的 trait 侧同一限制）",
        ));
    }
    let item_attrs = &item.attrs;
    let self_ty = item.self_ty.clone();
    let mut emitted: Vec<TokenStream> = Vec::new();
    for entry in &item.items {
        match entry {
            syn::ImplItem::Fn(function) => {
                let method = Method::parse(&function.attrs, &function.sig, false)?;
                let signature = method.signature(true);
                let docs = &method.attrs;
                let block = &function.block;
                emitted.push(quote! {
                    #(#docs)*
                    #signature {
                        ::std::boxed::Box::pin(async move #block)
                    }
                });
            }
            other => emitted.push(quote!(#other)),
        }
    }
    Ok(quote! {
        #(#item_attrs)*
        impl #trait_path for #self_ty {
            #(#emitted)*
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    #[test]
    fn rejects_borrowed_call_context() {
        let err = service(
            quote!(name = "bad", version = 1),
            quote! {
                pub trait Bad {
                    async fn m(&self, ctx: &CallContext) -> Result<String, String>;
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("CallContext") && err.contains("按值传递"),
            "{err}"
        );
    }

    #[test]
    fn rejects_duplicate_call_context() {
        let err = service(
            quote!(name = "bad", version = 1),
            quote! {
                pub trait Bad {
                    async fn m(&self, a: CallContext, #[ctx] b: MyCtx) -> Result<String, String>;
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("至多只能声明一个 `CallContext`"), "{err}");
    }

    #[test]
    fn rejects_stream_sink_without_stream_attr() {
        let err = service(
            quote!(name = "bad", version = 1),
            quote! {
                pub trait Bad {
                    async fn m(&self, sink: StreamSink) -> Result<(), String>;
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("#[stream]"), "{err}");
    }

    #[test]
    fn rejects_stream_attr_without_stream_sink() {
        let err = service(
            quote!(name = "bad", version = 1),
            quote! {
                pub trait Bad {
                    #[stream]
                    async fn m(&self, n: u32) -> Result<(), String>;
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("StreamSink"), "{err}");
    }

    #[test]
    fn rejects_zero_stream_window() {
        let err = service(
            quote!(name = "bad", version = 1, stream_window = 0),
            quote! {
                pub trait Bad {
                    async fn m(&self) -> Result<String, String>;
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("stream_window") && err.contains("0"), "{err}");
    }
}
