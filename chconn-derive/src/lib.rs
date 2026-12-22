//! Derive macros for `chconn`.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::{Data, DeriveInput, Error, Expr, Fields, Lit, Meta, Token, Type, parse_macro_input};

/// Derives `chconn::Row` for a struct with named fields that also derives
/// `serde::Deserialize` (to be fetched), `serde::Serialize` (to be
/// inserted), or both.
///
/// Every field is a column, in order: rows are read and written by position.
/// The column names are the field names, or `#[serde(rename = "..")]` /
/// `#[serde(rename(serialize = "..", deserialize = ".."))]` (the two must
/// agree), and `#[serde(rename_all = "..")]` on the struct renames the fields
/// that have no `rename` of their own by any rule serde accepts (a split
/// `rename_all(serialize = "..", deserialize = "..")` must agree too).
/// `#[serde(flatten)]`, `#[serde(alias)]` and skipping a field
/// (`skip`, `skip_serializing`, `skip_serializing_if`, `skip_deserializing`)
/// are rejected, and so is any container attribute that can change the
/// order or shape serde reads the fields in (`from`, `try_from`, `into`,
/// `transparent`, `remote`, `tag`, `content`, `untagged`, ...); only
/// `deny_unknown_fields`, `default`, `bound`, `crate`, `expecting` and
/// `rename` and `rename_all` are accepted. A struct may borrow with one lifetime
/// (`struct R<'a> { s: &'a str }`) but have no type or const parameters.
///
/// A struct with no serde attributes other than `rename_all`, field `rename`s, and
/// `borrow`s on fields read directly (below), is read field by field from
/// its columns rather than through serde's struct visitor; both read the
/// same values and fail the same way. Such a struct's own `Deserialize` impl
/// is not called: each field is read with its type's `Deserialize` (or
/// directly, below), so a hand-written impl for the struct is bypassed; add
/// any container attribute, such as `#[serde(deny_unknown_fields)]`, to read
/// through it.
///
/// Fields read directly are recognised by the type's name as written:
/// `u8`–`u128`, `i8`–`i128`, `f32`, `f64`, `String` and `&str`, and `Option`
/// of one of these. A type alias or a local type with one of these names
/// (say, `type String = MyString;`) is treated as that type and can fail to
/// compile; write its path another way (`crate::String`) to read it through
/// serde.
///
/// `fetch` checks each field of one of these types but `Option` against its
/// column's server type when the result's header arrives, unless the field
/// has a serde attribute other than `rename` or `borrow`, or the struct one
/// other than `deny_unknown_fields` or `rename_all`; every other field is checked per row.
#[proc_macro_derive(Row)]
pub fn derive_row(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    row(input).unwrap_or_else(Error::into_compile_error).into()
}

fn row(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let fields = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(f) if !f.named.is_empty() => &f.named,
            _ => {
                return Err(Error::new(
                    name.span(),
                    "`Row` needs a struct with named fields",
                ));
            }
        },
        _ => {
            return Err(Error::new(
                name.span(),
                "`Row` can only be derived for structs",
            ));
        }
    };
    if let Some(p) = input.generics.type_params().next() {
        return Err(Error::new_spanned(
            p,
            "`Row` cannot be derived for generic structs",
        ));
    }
    if let Some(p) = input.generics.const_params().next() {
        return Err(Error::new_spanned(
            p,
            "`Row` cannot be derived for generic structs",
        ));
    }
    // The direct read is generated only when serde would read each field
    // plainly, in order: no container attribute, no field attribute but
    // `rename`, or `borrow` on a field read directly.
    let container = serde_metas(&input.attrs)?;
    let mut direct = container.iter().all(|m| m.path().is_ident("rename_all"));
    // Field types are checked against the result's header only where serde
    // reads each field with its own type: no container attribute that can
    // change that (`deny_unknown_fields` and `rename_all` do not), no field
    // attribute but `rename`, or `borrow` on a field read directly.
    let checked = container
        .iter()
        .all(|m| m.path().is_ident("deny_unknown_fields") || m.path().is_ident("rename_all"));
    let mut rule: Option<(RenameRule, &Meta)> = None;
    for meta in &container {
        if meta.path().is_ident("rename_all") {
            let mut set = |name: String, value: &Expr| {
                let r = RenameRule::parse(&name).ok_or_else(|| {
                    Error::new_spanned(value, format!("unknown rename rule `{name}`"))
                })?;
                if rule.is_some_and(|(old, _)| old != r) {
                    return Err(Error::new_spanned(
                        meta,
                        "`Row` needs one column name: \
                         `serialize` and `deserialize` renames differ",
                    ));
                }
                rule = Some((r, meta));
                Ok(())
            };
            match meta {
                Meta::NameValue(nv) => set(string(&nv.value)?, &nv.value)?,
                Meta::List(l) => {
                    for m in l.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                        if let Meta::NameValue(nv) = &m
                            && (nv.path.is_ident("deserialize") || nv.path.is_ident("serialize"))
                        {
                            set(string(&nv.value)?, &nv.value)?;
                        }
                    }
                }
                Meta::Path(_) => {}
            }
            continue;
        }
        // Both directions are positional over the fields: only attributes
        // that keep serde reading the struct's own fields in order are fine.
        const KEEP_ORDER: [&str; 6] = [
            "deny_unknown_fields",
            "default",
            "bound",
            "crate",
            "expecting",
            "rename",
        ];
        if !KEEP_ORDER.iter().any(|k| meta.path().is_ident(k)) {
            let attr = meta.path().get_ident().map_or_else(
                || "this attribute".to_string(),
                |i| format!("`#[serde({i})]`"),
            );
            return Err(Error::new_spanned(
                meta.path(),
                format!(
                    "`Row` does not support {attr}: it can change the order or shape serde \
                     reads the fields in, and columns map to fields by position"
                ),
            ));
        }
    }
    // `Value<'__v>` is the struct with its lifetime (if any) replaced by
    // `'__v`. The direct read reads rows with lifetime `read`: the struct's
    // own, so that its field types can be written as they are.
    let with_lifetime = |lt: &str| {
        let mut g = input.generics.clone();
        if let Some(param) = g.lifetimes_mut().next() {
            param.lifetime = syn::Lifetime::new(lt, Span::call_site());
        }
        let ty_generics = g.split_for_impl().1;
        quote! { #name #ty_generics }
    };
    let mut lifetimes = input.generics.lifetimes();
    let read = match (lifetimes.next(), lifetimes.next()) {
        (None, _) => quote! { '__v },
        (Some(lt), None) => {
            let lt = &lt.lifetime;
            quote! { #lt }
        }
        (Some(_), Some(lt)) => {
            return Err(Error::new(
                lt.lifetime.span(),
                "`Row` cannot be derived for structs with several lifetimes",
            ));
        }
    };
    let value = with_lifetime("'__v");
    let mut columns = Vec::new();
    let mut bounds = Vec::new();
    let mut reads = Vec::new();
    let mut slots = Vec::new();
    let mut binds = Vec::new();
    let mut types = Vec::new();
    for f in fields {
        let mut plain = true;
        let mut renamed: Option<(String, Span)> = None;
        for meta in serde_metas(&f.attrs)? {
            match &meta {
                // Fields map to columns by position, in both directions.
                Meta::Path(p)
                    if p.is_ident("skip")
                        || p.is_ident("skip_serializing")
                        || p.is_ident("skip_deserializing") =>
                {
                    return Err(Error::new_spanned(
                        p,
                        "`Row` does not support skipping a field: every field is a column",
                    ));
                }
                Meta::NameValue(nv) if nv.path.is_ident("skip_serializing_if") => {
                    return Err(Error::new_spanned(
                        &nv.path,
                        "`Row` does not support skipping a field: every field is a column",
                    ));
                }
                Meta::Path(p) if p.is_ident("flatten") => {
                    return Err(Error::new_spanned(
                        p,
                        "the row is read by position; list the fields instead of `flatten`",
                    ));
                }
                Meta::NameValue(nv) if nv.path.is_ident("alias") => {
                    return Err(Error::new_spanned(
                        &nv.path,
                        "columns are matched by one name; `alias` is not supported",
                    ));
                }
                // `rename = ".."` and `rename(serialize = "..", deserialize = "..")`,
                // in any number of lists and attributes: one name, as a
                // column has one.
                Meta::NameValue(nv) if nv.path.is_ident("rename") => {
                    rename(&mut renamed, &meta, string(&nv.value)?, &nv.value)?;
                }
                Meta::List(l) if l.path.is_ident("rename") => {
                    for m in l.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                        if let Meta::NameValue(nv) = &m
                            && (nv.path.is_ident("deserialize") || nv.path.is_ident("serialize"))
                        {
                            rename(&mut renamed, &meta, string(&nv.value)?, &nv.value)?;
                        }
                    }
                }
                _ => {}
            }
            // On a field read directly, `borrow` changes only the lifetimes
            // of serde's own impl; on another (a `Cow`, say) it changes how
            // serde reads it, which only serde's struct visitor does.
            let borrow =
                meta.path().is_ident("borrow") && direct_read(&f.ty, &quote! { 'static }).is_some();
            if !meta.path().is_ident("rename") && !borrow {
                direct = false;
                plain = false;
            }
        }
        let ident = f.ident.as_ref().expect("named field");
        let (column, column_span) = renamed.unwrap_or_else(|| {
            let name = ident.unraw().to_string();
            (
                rule.map_or(name.clone(), |(r, _)| r.apply(&name)),
                ident.span(),
            )
        });
        if columns.contains(&column) {
            return Err(Error::new(
                column_span,
                format!("`Row` reads column `{column}` into two fields"),
            ));
        }
        let i = columns.len();
        let st = quote! { 'static };
        let ty = &f.ty;
        bounds.push(quote! { #ty: ::chconn::__private::Deserialize<#read> });
        types.push(match direct_type(&f.ty, &st) {
            Some(ty_static) if checked && plain => {
                let written = quote!(#ty).to_string().replace("& ", "&");
                quote! {
                    ::core::option::Option::Some((
                        #written,
                        <#ty_static as ::chconn::__private::Field<'static>>::accepts,
                    ))
                }
            }
            _ => quote! { ::core::option::Option::None },
        });
        reads.push(match (direct_read(&f.ty, &read), direct_read(&f.ty, &st)) {
            (Some(direct), Some(ty_static)) => {
                slots.push(quote! {
                    #ident: ::chconn::__private::Slot<
                        <#ty_static as ::chconn::__private::Field<'static>>::Col,
                    >
                });
                binds.push(quote! {
                    block.#ident.bind::<#ty_static>(&mut cols[map[#i]]);
                });
                quote! {
                    #ident: if block.#ident.direct {
                        <#direct as ::chconn::__private::Field<#read>>::get(&block.#ident.col, row, #column)?
                    } else {
                        ::chconn::__private::other(&cols[map[#i]], row, #column)?
                    }
                }
            }
            _ => quote! {
                #ident: ::chconn::__private::cell(&cols[map[#i]], row, #column)?
            },
        });
        columns.push(column);
    }

    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    if !direct {
        return Ok(quote! {
            #[automatically_derived]
            impl #impl_generics ::chconn::Row for #name #ty_generics #where_clause {
                const COLUMN_NAMES: &'static [&'static str] = &[#(#columns),*];
                const __TYPES: &'static [::chconn::__private::FieldType] = &[#(#types),*];
                type Value<'__v> = #value;
                type __Block = ();
            }
        });
    }
    let block = format_ident!("__ChconnRowBlock{}", name);
    // A borrowing row's block reads rows of any lifetime into it.
    let (read_generics, row_r) = if input.generics.lifetimes().next().is_some() {
        (quote! { <#read, '__r> }, with_lifetime("'__r"))
    } else {
        (quote! { <#read> }, quote! { #name })
    };
    // In an anonymous const, so the block type is not an item of the user's module.
    Ok(quote! {
        const _: () = {
        /// The current block's columns bound to a `#[derive(Row)]` struct's fields.
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        #[derive(Default)]
        pub struct #block {
            #(#slots,)*
        }

        #[automatically_derived]
        impl #impl_generics ::chconn::Row for #name #ty_generics #where_clause {
            const COLUMN_NAMES: &'static [&'static str] = &[#(#columns),*];
            const __TYPES: &'static [::chconn::__private::FieldType] = &[#(#types),*];
            type Value<'__v> = #value;
            type __Block = #block;

            #[inline]
            fn __bind(
                block: &mut #block,
                cols: &mut [::chconn::codec::column::AnyColumn],
                map: &[usize],
            ) {
                #(#binds)*
            }
        }

        // Bound on each field's `Deserialize`: a row that has none still
        // derives `Row`, without this impl, and can be inserted.
        #[automatically_derived]
        impl #read_generics ::chconn::__private::BlockRead<#read, #row_r> for #block
        where
            #(#bounds,)*
        {
            #[inline]
            fn read(
                &#read self,
                cols: &#read [::chconn::codec::column::AnyColumn],
                map: &#read [usize],
                row: usize,
            ) -> ::chconn::Result<#name #ty_generics> {
                let block = self;
                ::core::result::Result::Ok(#name { #(#reads),* })
            }
        }
        };
    })
}

/// The type a field is read as when `chconn::__private::Field` reads it
/// directly: a primitive number, `String` or `&str` (given `lifetime`).
/// Every other type is read through serde.
fn direct_type(ty: &Type, lifetime: &proc_macro2::TokenStream) -> Option<proc_macro2::TokenStream> {
    const NAMES: [&str; 13] = [
        "i8", "u8", "i16", "u16", "i32", "u32", "i64", "u64", "i128", "u128", "f32", "f64",
        "String",
    ];
    let single = |t: &Type| match t {
        Type::Path(p) if p.qself.is_none() && p.path.leading_colon.is_none() => {
            match p.path.segments.iter().collect::<Vec<_>>()[..] {
                [seg] if seg.arguments.is_none() => Some(seg.ident.to_string()),
                _ => None,
            }
        }
        _ => None,
    };
    match ty {
        Type::Reference(r)
            if r.mutability.is_none() && single(&r.elem).as_deref() == Some("str") =>
        {
            Some(quote! { &#lifetime str })
        }
        _ => single(ty)
            .filter(|n| NAMES.contains(&n.as_str()))
            .map(|_| quote! { #ty }),
    }
}

/// The type a field is read as directly: a [`direct_type`], or an `Option`
/// of one, written `Option<..>`.
fn direct_read(ty: &Type, lifetime: &proc_macro2::TokenStream) -> Option<proc_macro2::TokenStream> {
    let Type::Path(p) = ty else {
        return direct_type(ty, lifetime);
    };
    match p.path.segments.iter().collect::<Vec<_>>()[..] {
        [seg] if p.qself.is_none() && p.path.leading_colon.is_none() && seg.ident == "Option" => {
            let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
                return None;
            };
            match args.args.iter().collect::<Vec<_>>()[..] {
                [syn::GenericArgument::Type(inner)] => {
                    let inner = direct_type(inner, lifetime)?;
                    Some(quote! { ::core::option::Option<#inner> })
                }
                _ => None,
            }
        }
        _ => direct_type(ty, lifetime),
    }
}

/// Records a field's column name `name` (from `value`, in `meta`); an error
/// if an earlier rename of the field gave another.
fn rename(
    renamed: &mut Option<(String, Span)>,
    meta: &Meta,
    name: String,
    value: &Expr,
) -> syn::Result<()> {
    if renamed.as_ref().is_some_and(|(n, _)| *n != name) {
        return Err(Error::new_spanned(
            meta,
            "`Row` needs one column name: \
             `serialize` and `deserialize` renames differ",
        ));
    }
    *renamed = Some((name, syn::spanned::Spanned::span(value)));
    Ok(())
}

/// The items of every `#[serde(..)]` attribute.
fn serde_metas(attrs: &[syn::Attribute]) -> syn::Result<Vec<Meta>> {
    let mut out = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        out.extend(attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?);
    }
    Ok(out)
}

fn string(e: &Expr) -> syn::Result<String> {
    match e {
        Expr::Lit(l) => match &l.lit {
            Lit::Str(s) => Ok(s.value()),
            _ => Err(Error::new_spanned(e, "expected a string")),
        },
        _ => Err(Error::new_spanned(e, "expected a string")),
    }
}

/// A `rename_all` rule: how serde turns a field's name into its wire name.
#[derive(Clone, Copy, PartialEq)]
enum RenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameRule {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => return None,
        })
    }

    /// The name of a field written in snake case (`field`), as serde
    /// computes it.
    fn apply(self, field: &str) -> String {
        match self {
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal => {
                let mut out = String::with_capacity(field.len());
                let mut up = true;
                for c in field.chars() {
                    if c == '_' {
                        up = true;
                    } else if up {
                        out.push(c.to_ascii_uppercase());
                        up = false;
                    } else {
                        out.push(c);
                    }
                }
                out
            }
            Self::Camel => {
                let pascal = Self::Pascal.apply(field);
                let mut chars = pascal.chars();
                chars.next().map_or(String::new(), |first| {
                    first.to_ascii_lowercase().to_string() + chars.as_str()
                })
            }
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => field.to_ascii_uppercase().replace('_', "-"),
        }
    }
}
