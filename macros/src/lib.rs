use proc_macro::TokenStream;
use quote::quote;
use syn::{
    parse::{Parse, ParseStream},
    parse_macro_input,
    punctuated::Punctuated,
    Expr, ExprLit, FnArg, Ident, ItemFn, Lit, LitStr, Meta, Pat, Token,
};

// =============================================================================
// #[instrument]
// =============================================================================

/// Instruments a function to create a span when called.
///
/// This is a facade for `tracing::instrument`.
///
/// # Arguments
/// * `level` - The log level to use. Defaults to info.
/// * `name` - Sets the name of the span. Defaults to the function name.
/// * `skip` - A list of arguments to skip logging.
///
/// # Example
/// ```rust,ignore
/// #[instrument(level = "debug", skip(y))]
/// fn my_fn(x: u32, y: u32) { /* ... */ }
/// ```
#[proc_macro_attribute]
pub fn instrument(args: TokenStream, item: TokenStream) -> TokenStream {
    let args_parsed = parse_macro_input!(args with Punctuated::<Meta, Token![,]>::parse_terminated);
    let item_fn = parse_macro_input!(item as ItemFn);

    let fn_name_ident = item_fn.sig.ident.clone();
    let fn_name_str = fn_name_ident.to_string();

    let mut level = "info".to_string();
    let mut name = fn_name_str.clone();
    let mut skip = Vec::new();

    // Parse attributes
    for meta in args_parsed {
        match meta {
            Meta::NameValue(nv) => {
                if nv.path.is_ident("level") {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Str(lit), ..
                    }) = nv.value
                    {
                        level = lit.value();
                    }
                } else if nv.path.is_ident("name") {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Str(lit), ..
                    }) = nv.value
                    {
                        name = lit.value();
                    }
                }
            }
            Meta::List(list) if list.path.is_ident("skip") => {
                let nested_ids = list
                    .parse_args_with(Punctuated::<Ident, Token![,]>::parse_terminated)
                    .unwrap_or_default();
                for id in nested_ids {
                    skip.push(id.to_string());
                }
            }
            _ => {}
        }
    }

    let macro_path = level_to_macro_path(&level);

    // Build format string and arguments
    // We prefix with "span_enter: " to make it easily parsable for host tools
    let mut fmt_str = String::from("span_enter: ");
    fmt_str.push_str(&name);

    let mut log_args = Vec::new();
    let mut first = true;
    let mut has_args = false;

    for input in &item_fn.sig.inputs {
        if let FnArg::Typed(pat_type) = input {
            if let Pat::Ident(pat_ident) = &*pat_type.pat {
                let arg_name = pat_ident.ident.to_string();
                if !skip.contains(&arg_name) {
                    if first {
                        fmt_str.push('(');
                        first = false;
                    } else {
                        fmt_str.push_str(", ");
                    }
                    fmt_str.push_str(&arg_name);
                    fmt_str.push_str("={}");
                    let ident = &pat_ident.ident;
                    log_args.push(quote!(#ident));
                    has_args = true;
                }
            }
        }
    }

    if has_args {
        fmt_str.push(')');
    }

    let fmt_str_with_ctx = format!(
        "ctx={{:016x}}{{:016x}}:{{:016x}} parent={{:016x}} {}",
        fmt_str
    );
    let exit_fmt_str = format!(
        "ctx={{:016x}}{{:016x}}:{{:016x}} parent={{:016x}} span_exit: {}",
        name
    );

    let block = &item_fn.block;
    let attrs = &item_fn.attrs;
    let vis = &item_fn.vis;
    let sig = &item_fn.sig;
    let is_async = sig.asyncness.is_some();

    let expanded = if is_async {
        quote! {
            #(#attrs)*
            #vis #sig {
                let __parent_ctx = ::tracing_defmt::context::get_active();
                let __ctx = match __parent_ctx {
                    Some(p) => p.child(),
                    None => ::tracing_defmt::context::TraceContext::new_root(),
                };

                #macro_path!(
                    #fmt_str_with_ctx,
                    __ctx.trace_id_high(),
                    __ctx.trace_id_low(),
                    __ctx.span_id_u64(),
                    __ctx.parent_span_id_u64(),
                    #(#log_args),*
                );

                let __future = async move {
                    struct ExitGuard(::tracing_defmt::context::TraceContext);
                    impl Drop for ExitGuard {
                        fn drop(&mut self) {
                            #macro_path!(
                                #exit_fmt_str,
                                self.0.trace_id_high(), self.0.trace_id_low(),
                                self.0.span_id_u64(), self.0.parent_span_id_u64()
                            );
                        }
                    }
                    let _exit = ExitGuard(__ctx);
                    #block
                };

                ::tracing_defmt::context::Instrument::instrument(__future, __ctx).await
            }
        }
    } else {
        quote! {
            #(#attrs)*
            #vis #sig {
                let __parent_ctx = ::tracing_defmt::context::get_active();
                let __ctx = match __parent_ctx {
                    Some(p) => p.child(),
                    None => ::tracing_defmt::context::TraceContext::new_root(),
                };

                let _guard = ::tracing_defmt::context::EnterGuard::new(__ctx);

                #macro_path!(
                    #fmt_str_with_ctx,
                    __ctx.trace_id_high(),
                    __ctx.trace_id_low(),
                    __ctx.span_id_u64(),
                    __ctx.parent_span_id_u64(),
                    #(#log_args),*
                );

                struct DefmtInstrumentExitGuard {
                    ctx: ::tracing_defmt::context::TraceContext,
                }
                impl Drop for DefmtInstrumentExitGuard {
                    fn drop(&mut self) {
                        #macro_path!(
                            #exit_fmt_str,
                            self.ctx.trace_id_high(),
                            self.ctx.trace_id_low(),
                            self.ctx.span_id_u64(),
                            self.ctx.parent_span_id_u64()
                        );
                    }
                }
                let _exit_guard = DefmtInstrumentExitGuard { ctx: __ctx };

                #block
            }
        }
    };

    TokenStream::from(expanded)
}

/// Isolate an async executor task without creating a lifetime-long span.
/// Task parents must be passed explicitly; nested guards survive yields only
/// inside this task. Place before the executor's task attribute.
#[proc_macro_attribute]
pub fn isolate(args: TokenStream, item: TokenStream) -> TokenStream {
    let function = parse_macro_input!(item as ItemFn);
    if !args.is_empty() || function.sig.asyncness.is_none() {
        return syn::Error::new_spanned(
            &function.sig,
            "isolate requires an async function and no arguments",
        )
        .to_compile_error()
        .into();
    }
    let ItemFn {
        attrs,
        vis,
        sig,
        block,
    } = function;
    quote! {
        #(#attrs)*
        #vis #sig {
            ::tracing_defmt::context::Instrument::with_context(async move #block, None).await
        }
    }
    .into()
}

// =============================================================================
// Log Macros
// =============================================================================

struct LogArgs {
    fields: Vec<(String, Expr)>,
    fmt_str: Option<LitStr>,
    fmt_args: Vec<Expr>,
}

impl Parse for LogArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut fields = Vec::new();
        let mut fmt_str = None;
        let mut fmt_args = Vec::new();
        let mut has_fmt_str = false;

        while !input.is_empty() {
            // 1. Check for key-value: key = value
            if input.peek(Ident) && input.peek2(Token![=]) {
                let key: Ident = input.parse()?;
                let _eq: Token![=] = input.parse()?;
                let val: Expr = input.parse()?;
                fields.push((key.to_string(), val));

                if input.peek(Token![,]) {
                    let _ = input.parse::<Token![,]>();
                }
                continue;
            }

            // 2. Check for target: target: value (ignore)
            if input.peek(Ident) && input.peek2(Token![:]) {
                let _key: Ident = input.parse()?;
                let _colon: Token![:] = input.parse()?;
                let _val: Expr = input.parse()?;
                if input.peek(Token![,]) {
                    let _ = input.parse::<Token![,]>();
                }
                continue;
            }

            // 3. Check for Format String (LitStr)
            if !has_fmt_str && input.peek(LitStr) {
                fmt_str = Some(input.parse()?);
                has_fmt_str = true;
                if input.peek(Token![,]) {
                    let _ = input.parse::<Token![,]>();
                }
                continue;
            }

            // 4. Expression
            let expr: Expr = input.parse()?;
            if has_fmt_str {
                // If we have a format string, this is a format argument
                fmt_args.push(expr);
            } else {
                // If we don't have a format string, this is a shorthand field
                // `x` -> `x = x`
                if let Expr::Path(ep) = &expr {
                    if let Some(ident) = ep.path.get_ident() {
                        fields.push((ident.to_string(), expr.clone()));
                    } else {
                        // Ignore complex expressions that aren't fields or fmt args
                    }
                }
            }

            if input.peek(Token![,]) {
                let _ = input.parse::<Token![,]>();
            }
        }

        Ok(LogArgs {
            fields,
            fmt_str,
            fmt_args,
        })
    }
}

fn impl_log_macro(level: &str, args: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as LogArgs);
    let macro_path = level_to_macro_path(level);

    let mut final_fmt_str = if let Some(fs) = args.fmt_str {
        fs.value()
    } else {
        String::new()
    };

    let mut final_args = args.fmt_args;

    // Append fields to format string
    // defmt doesn't support structured fields disjoint from the message.
    // We append them: "msg, key={}, key2={}"
    let mut first = true;
    for (key, val) in args.fields {
        if first {
            if !final_fmt_str.is_empty() {
                final_fmt_str.push_str(", ");
            }
            first = false;
        } else {
            final_fmt_str.push_str(", ");
        }
        final_fmt_str.push_str(&key);
        final_fmt_str.push_str("={}");
        final_args.push(val);
    }

    let with_ctx_str = format!(
        "ctx={{:016x}}{{:016x}}:{{:016x}} parent={{:016x}} {}",
        final_fmt_str
    );

    quote! {
        if let Some(__ctx) = ::tracing_defmt::context::get_active() {
            #macro_path!(
                #with_ctx_str,
                __ctx.trace_id_high(),
                __ctx.trace_id_low(),
                __ctx.span_id_u64(),
                __ctx.parent_span_id_u64(),
                #(#final_args),*
            )
        } else {
            #macro_path!(#final_fmt_str, #(#final_args),*)
        }
    }
    .into()
}

#[proc_macro]
pub fn trace(input: TokenStream) -> TokenStream {
    impl_log_macro("trace", input)
}

#[proc_macro]
pub fn debug(input: TokenStream) -> TokenStream {
    impl_log_macro("debug", input)
}

#[proc_macro]
pub fn info(input: TokenStream) -> TokenStream {
    impl_log_macro("info", input)
}

#[proc_macro]
pub fn warn(input: TokenStream) -> TokenStream {
    impl_log_macro("warn", input)
}

#[proc_macro]
pub fn error(input: TokenStream) -> TokenStream {
    impl_log_macro("error", input)
}

// =============================================================================
// Helpers
// =============================================================================

fn level_to_macro_path(level: &str) -> proc_macro2::TokenStream {
    match level {
        "trace" => quote!(::tracing_defmt::defmt::trace),
        "debug" => quote!(::tracing_defmt::defmt::debug),
        "info" => quote!(::tracing_defmt::defmt::info),
        "warn" => quote!(::tracing_defmt::defmt::warn),
        "error" => quote!(::tracing_defmt::defmt::error),
        _ => quote!(::tracing_defmt::defmt::info),
    }
}
