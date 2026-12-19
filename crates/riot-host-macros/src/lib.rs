//! 宿主命令表的过程宏。
//!
//! 一条宿主命令要能被桌面窗口和远程网页同时调到，过去得在五处各写一遍
//! （`generate_handler!`、`build.rs` 的 `COMMANDS`、capability 的放行、
//! `remote/dispatch.rs` 的参数拆包、前端的命令名），只靠 `tests/acl.rs` 的
//! 文本解析对齐。现在只有一份清单：`src-tauri/src/command_table.rs`。
//!
//! - [`macro@host_command`]：标在共用命令上。照常挂 `tauri::command`（桌面构建），
//!   再按函数签名生成一个远程分发函数 `__remote__<名字>` —— 参数名、
//!   顺序、类型都来自签名本身，手写拆包时"两个 String 参数写反了"这类错
//!   不再可能。
//! - [`command_table!`]：读那份清单，生成 Tauri 的 `invoke_handler`、远程的
//!   `dispatch_command` 和全部命令名 `COMMAND_NAMES`。桌面专用命令的远程
//!   版本必须手写在 `remote::desktop` 里、和命令同名 —— 漏写一条编译不过。
//!
//! `build.rs` 不用这两个宏：它 `include!` 同一个清单文件，换成自己的
//! `macro_rules!` 读出命令名（生成 ACL 和前端的命令名类型）。

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    FnArg, GenericArgument, Ident, ItemFn, Pat, PathArguments, ReturnType, Token, Type, braced,
    parse_macro_input,
};

/// Tauri 的参数命名规则：Rust 的 `session_id` 在 JSON 里是 `sessionId`。
fn camel(ident: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in ident.trim_start_matches('_').chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// 路径类型的最后一段和它的第一个类型参数：`State<'_, AppState>` →
/// (`State`, `Some(AppState)`)。
fn last_segment(ty: &Type) -> Option<(String, Option<&Type>)> {
    let Type::Path(p) = ty else { return None };
    let seg = p.path.segments.last()?;
    let arg = match &seg.arguments {
        PathArguments::AngleBracketed(a) => a.args.iter().find_map(|g| match g {
            GenericArgument::Type(t) => Some(t),
            _ => None,
        }),
        _ => None,
    };
    Some((seg.ident.to_string(), arg))
}

/// 共用命令：桌面经 Tauri IPC、远程经 WebSocket 调同一个函数。
///
/// 远程分发按参数类型取值：
/// - `State<'_, AppState>` / `State<'_, term::Terminals>` / `State<'_, remote::Remote>`
///   → 宿主的三份状态；
/// - `Channel<T>` → 这条连接上的通道，参数名按 camelCase；
/// - 其余 → 从参数袋里按 camelCase 名取出来反序列化。
///
/// 返回值：`HostResult<ipc::Response>` 原样回字节，其余 `HostResult<T>` 按
/// 结果帧回，别的类型（`bool`、`Vec<_>`、无返回值）一律按成功回。
#[proc_macro_attribute]
pub fn host_command(attr: TokenStream, item: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return syn::Error::new(Span::call_site(), "host_command 不带参数")
            .to_compile_error()
            .into();
    }
    let func = parse_macro_input!(item as ItemFn);
    match remote_fn(&func) {
        Ok(remote) => quote! {
            #[cfg_attr(feature = "desktop", tauri::command)]
            #func
            #remote
        }
        .into(),
        Err(e) => {
            let e = e.to_compile_error();
            quote! { #func #e }.into()
        }
    }
}

fn remote_fn(func: &ItemFn) -> syn::Result<TokenStream2> {
    let name = &func.sig.ident;
    let remote_name = format_ident!("__remote__{}", name);
    let mut lets = Vec::new();
    let mut args = Vec::new();
    for (i, input) in func.sig.inputs.iter().enumerate() {
        let FnArg::Typed(pt) = input else {
            return Err(syn::Error::new(input.span(), "宿主命令不能是方法"));
        };
        let Pat::Ident(pi) = &*pt.pat else {
            return Err(syn::Error::new(pt.pat.span(), "宿主命令的参数必须是普通标识符"));
        };
        let key = camel(&pi.ident.to_string());
        let var = format_ident!("__a{}", i);
        let span = pt.ty.span();
        let value = match last_segment(&pt.ty) {
            Some((seg, inner)) if seg == "State" => {
                let which = inner
                    .and_then(last_segment)
                    .map(|(s, _)| s)
                    .unwrap_or_default();
                match which.as_str() {
                    "AppState" => quote_spanned! {span=> call.state() },
                    "Terminals" => quote_spanned! {span=> call.terms() },
                    "Remote" => quote_spanned! {span=> call.remote() },
                    _ => {
                        return Err(syn::Error::new(
                            pt.ty.span(),
                            "远程分发只认 AppState / Terminals / Remote 三份状态；\
                             用到别的状态的命令放进命令表的 desktop 组，远程版本手写",
                        ));
                    }
                }
            }
            Some((seg, _)) if seg == "Channel" => quote_spanned! {span=> call.chan(#key)? },
            _ => quote_spanned! {span=> call.take(#key)? },
        };
        lets.push(quote! { let #var = #value; });
        args.push(var);
    }
    let call_expr = if func.sig.asyncness.is_some() {
        quote! { #name(#(#args),*).await }
    } else {
        quote! { #name(#(#args),*) }
    };
    let wrap = match &func.sig.output {
        ReturnType::Default => quote! { val },
        ReturnType::Type(_, ty) => match last_segment(ty) {
            Some((seg, inner)) if seg == "HostResult" => {
                let raw = inner
                    .and_then(last_segment)
                    .is_some_and(|(s, _)| s == "Response");
                if raw { quote! { raw } } else { quote! { ok } }
            }
            _ => quote! { val },
        },
    };
    Ok(quote! {
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub(crate) async fn #remote_name(
            call: &mut crate::remote::dispatch::Call<'_>,
        ) -> ::std::result::Result<crate::remote::dispatch::Outcome, ::riot_protocol::UiError> {
            #(#lets)*
            crate::remote::dispatch::#wrap(#call_expr)
        }
    })
}

/// `组名 { 命令, 命令, … }`
struct Group {
    name: Ident,
    commands: Punctuated<Ident, Token![,]>,
}

impl Parse for Group {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        let body;
        braced!(body in input);
        Ok(Self {
            name,
            commands: Punctuated::parse_terminated(&body)?,
        })
    }
}

struct Table {
    shared: Vec<Ident>,
    desktop: Vec<Ident>,
}

impl Parse for Table {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let shared: Group = input.parse()?;
        let desktop: Group = input.parse()?;
        if shared.name != "shared" || desktop.name != "desktop" {
            return Err(syn::Error::new(
                shared.name.span(),
                "命令表的格式是 `shared { … } desktop { … }`，按这个顺序",
            ));
        }
        Ok(Self {
            shared: shared.commands.into_iter().collect(),
            desktop: desktop.commands.into_iter().collect(),
        })
    }
}

/// 读命令表（`src-tauri/src/command_table.rs`），生成：
///
/// - `invoke_handler()`（只在桌面构建里）：交给 `Builder::invoke_handler`；
/// - `dispatch_command(cmd, call)`：远程分发，共用命令走 `#[host_command]`
///   生成的函数，桌面专用命令走 `remote::desktop::<名字>`；
/// - `COMMAND_NAMES`：全部命令名，测试用。
#[proc_macro]
pub fn command_table(input: TokenStream) -> TokenStream {
    let Table { shared, desktop } = parse_macro_input!(input as Table);
    let mut seen = std::collections::HashSet::new();
    for id in shared.iter().chain(&desktop) {
        if !seen.insert(id.to_string()) {
            return syn::Error::new(id.span(), format!("命令 `{id}` 在表里出现了两次"))
                .to_compile_error()
                .into();
        }
    }
    let all: Vec<&Ident> = shared.iter().chain(&desktop).collect();
    let names: Vec<String> = all.iter().map(|i| i.to_string()).collect();
    let shared_names: Vec<String> = shared.iter().map(|i| i.to_string()).collect();
    let shared_remote: Vec<Ident> = shared
        .iter()
        .map(|i| format_ident!("__remote__{}", i))
        .collect();
    let desktop_names: Vec<String> = desktop.iter().map(|i| i.to_string()).collect();
    quote! {
        /// 交给 `tauri::Builder::invoke_handler` 的处理函数（命令表里的全部命令）。
        #[cfg(feature = "desktop")]
        pub(crate) fn invoke_handler() -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
            tauri::generate_handler![#(#all),*]
        }

        /// 远程连接的一条命令 → 同一个处理函数（见 `remote/dispatch.rs`）。
        pub(crate) async fn dispatch_command(
            cmd: &str,
            call: &mut crate::remote::dispatch::Call<'_>,
        ) -> ::std::result::Result<crate::remote::dispatch::Outcome, ::riot_protocol::UiError> {
            match cmd {
                #(#shared_names => #shared_remote(call).await,)*
                #(#desktop_names => crate::remote::desktop::#desktop(call).await,)*
                other => ::std::result::Result::Err(
                    ::riot_protocol::ui_error!("host.remote.unknownCommand", command = other),
                ),
            }
        }

        /// 命令表里的全部命令名。
        #[allow(dead_code)]
        pub(crate) const COMMAND_NAMES: &[&str] = &[#(#names),*];
    }
    .into()
}
