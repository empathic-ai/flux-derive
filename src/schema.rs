use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{spanned::Spanned, Data, DeriveInput, Fields, LitStr};

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let path = match proc_macro_crate::crate_name("flux").map_err(|error| syn::Error::new(input.span(), error.to_string()))? {
        proc_macro_crate::FoundCrate::Itself => quote!(::flux::schema),
        proc_macro_crate::FoundCrate::Name(name) => {
            let name = format_ident!("{name}");
            quote!(::#name::schema)
        }
    };
    expand_with_path(input, path)
}

fn expand_with_path(input: DeriveInput, path: TokenStream) -> syn::Result<TokenStream> {
    let reject = |message| syn::Error::new(input.span(), message);
    if !input.generics.params.is_empty() {
        return Err(reject("Schema currently requires a concrete non-generic type"));
    }
    let mut database = false;
    let mut wire = false;
    let mut root_name = None;
    let mut subject = None;
    let mut type_rename = None;
    let mut enum_tag = None;
    let mut container_default = false;
    let mut rename_all = None;
    for attr in &input.attrs {
        if attr.path().is_ident("schema") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("database") { database = true; }
                else if meta.path.is_ident("wire") { wire = true; }
                else if meta.path.is_ident("name") { root_name = Some(meta.value()?.parse::<LitStr>()?); }
                else if meta.path.is_ident("rename_from") { type_rename = Some(meta.value()?.parse::<LitStr>()?); }
                else if meta.path.is_ident("id") {
                    if subject.is_some() { return Err(meta.error("Duplicate schema id")); }
                    subject = Some(meta.value()?.parse::<LitStr>()?);
                }
                else { return Err(meta.error("Expected database, wire, name, id, or rename_from")); }
                Ok(())
            })?;
        } else if attr.path().is_ident("serde") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("deny_unknown_fields") { Ok(()) }
                else if meta.path.is_ident("default") && !meta.input.peek(syn::Token![=]) { container_default = true; Ok(()) }
                else if meta.path.is_ident("tag") { enum_tag = Some(meta.value()?.parse::<LitStr>()?); Ok(()) }
                else if meta.path.is_ident("rename_all") {
                    if !meta.input.peek(syn::Token![=]) { return Err(meta.error("Use one rename_all rule for both directions")); }
                    let rule = meta.value()?.parse::<LitStr>()?;
                    rename_all = Some(RenameRule::parse(&rule.value()).ok_or_else(|| syn::Error::new(rule.span(), "Unknown rename_all rule"))?);
                    Ok(())
                }
                else { Err(meta.error("This container Serde option needs an explicit schema adapter")) }
            })?;
        }
    }
    let mut discovered = Vec::new();
    let mut scalar_enum = None;
    let fields = match &input.data {
        Data::Struct(data) => {
            if enum_tag.is_some() { return Err(reject("Serde tag is supported only for unit enums")); }
            let Fields::Named(fields) = &data.fields else { return Err(reject("Schema requires named fields")); };
            Some(fields)
        }
        Data::Enum(data) => {
            if container_default { return Err(reject("Serde container default is supported only for named structs")); }
            if enum_tag.is_none() && (database || wire || subject.is_some() || type_rename.is_some() || root_name.is_some()) {
                return Err(reject("Scalar enums are nested values; use a named wrapper for a managed root or identity"));
            }
            let mut variants = Vec::new();
            let mut variant_names = std::collections::BTreeSet::new();
            for variant in &data.variants {
                if !matches!(variant.fields, Fields::Unit) { return Err(reject("Schema enum payloads require an explicit adapter")); }
                let unraw = variant.ident.to_string().trim_start_matches("r#").to_owned();
                let mut name = LitStr::new(&rename_all.map_or(unraw.clone(), |rule| rule.apply_to_variant(&unraw)), variant.ident.span());
                for attr in &variant.attrs {
                    if attr.path().is_ident("serde") {
                        attr.parse_nested_meta(|meta| {
                            if meta.path.is_ident("rename") { name = meta.value()?.parse()?; Ok(()) }
                            else { Err(meta.error("Only enum variant rename is supported")) }
                        })?;
                    } else if attr.path().is_ident("schema") {
                        return Err(reject("Enum variant identity attributes are not yet supported"));
                    }
                }
                if name.value().is_empty() || !variant_names.insert(name.value()) {
                    return Err(syn::Error::new(name.span(), "Duplicate or empty serialized enum variant name"));
                }
                variants.push(name);
            }
            if let Some(tag) = enum_tag {
                discovered.push(quote! {
                    #path::DiscoveredField {
                        name: #tag.to_owned(), uuid: None, rename_from: None,
                        ty: #path::ValueType::StringEnum { variants: [#(#variants.to_owned()),*].into_iter().collect() }, required: true,
                    }
                });
            } else {
                scalar_enum = Some(quote!(#path::ValueType::StringEnum { variants: [#(#variants.to_owned()),*].into_iter().collect() }));
            }
            None
        }
        _ => return Err(reject("Schema supports named structs and tagged unit enums")),
    };
    for field in fields.into_iter().flat_map(|fields| &fields.named) {
        let name = field.ident.as_ref().unwrap();
        let ty = &field.ty;
        let unraw = name.to_string().trim_start_matches("r#").to_owned();
        let mut serialized = LitStr::new(&rename_all.map_or(unraw.clone(), |rule| rule.apply_to_field(&unraw)), name.span());
        let mut rename_from = None;
        let mut field_uuid = None;
        let mut defaulted = false;
        let mut skipped = false;
        for attr in &field.attrs {
            if attr.path().is_ident("schema") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("rename_from") { rename_from = Some(meta.value()?.parse::<LitStr>()?); Ok(()) }
                    else if meta.path.is_ident("id") {
                        if field_uuid.is_some() { return Err(meta.error("Duplicate field id")); }
                        field_uuid = Some(meta.value()?.parse::<LitStr>()?);
                        Ok(())
                    }
                    else { Err(meta.error("Expected rename_from or a UUID id string")) }
                })?;
            } else if attr.path().is_ident("serde") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("rename") { serialized = meta.value()?.parse()?; }
                    else if meta.path.is_ident("default") && !meta.input.peek(syn::Token![=]) { defaulted = true; }
                    else if meta.path.is_ident("skip") { skipped = true; }
                    else { return Err(meta.error("This Serde field option needs an explicit schema adapter")); }
                    Ok(())
                })?;
            }
        }
        if skipped { continue; }
        let rename = match rename_from { Some(value) => quote!(Some(#value.to_owned())), None => quote!(None) };
        let field_uuid = match field_uuid { Some(value) => quote!(Some(#value.to_owned())), None => quote!(None) };
        discovered.push(quote! {
            #path::DiscoveredField {
                name: #serialized.to_owned(), uuid: #field_uuid, rename_from: #rename,
                ty: <#ty as #path::SchemaValueType>::value_type(),
                required: !(#container_default || #defaulted || <#ty as #path::SchemaValueType>::accepts_missing()),
            }
        });
    }
    let name = &input.ident;
    if let Some(value_type) = scalar_enum {
        return Ok(quote! {
            impl #path::SchemaValueType for #name {
                fn value_type() -> #path::ValueType { #value_type }
            }
        });
    }
    let subject = match subject { Some(value) => quote!(Some(#value.to_owned())), None => quote!(None) };
    let type_rename = match type_rename { Some(value) => quote!(Some(#value.to_owned())), None => quote!(None) };
    let short_name = LitStr::new(name.to_string().trim_start_matches("r#"), name.span());
    let root_name = match root_name { Some(name) => quote!(#name.to_owned()), None => quote!(#short_name.to_owned()) };
    Ok(quote! {
        impl #path::SchemaValueType for #name {
            fn value_type() -> #path::ValueType {
                #path::ValueType::Reference { subject: #root_name }
            }
        }
        impl #path::Schema for #name {
            fn describe() -> #path::DiscoveredContract {
                #path::DiscoveredContract { name: #root_name, rename_from: #type_rename, subject: #subject, database: #database, wire: #wire, fields: vec![#(#discovered),*] }
            }
        }
        #path::inventory::submit! { #path::Registration { describe: <#name as #path::Schema>::describe, rust_type: ::std::any::type_name::<#name> } }
    })
}

/// Serde's `rename_all` rules, applied exactly as serde applies them, so
/// schema names always match the serialized names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RenameRule { Lower, Upper, Pascal, Camel, Snake, ScreamingSnake, Kebab, ScreamingKebab }

impl RenameRule {
    fn parse(rule: &str) -> Option<Self> {
        Some(match rule {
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

    /// Variants are written in PascalCase.
    fn apply_to_variant(self, variant: &str) -> String {
        match self {
            Self::Pascal => variant.to_owned(),
            Self::Lower => variant.to_ascii_lowercase(),
            Self::Upper => variant.to_ascii_uppercase(),
            Self::Camel => variant[..1].to_ascii_lowercase() + &variant[1..],
            Self::Snake => {
                let mut snake = String::new();
                for (index, ch) in variant.char_indices() {
                    if index > 0 && ch.is_uppercase() { snake.push('_'); }
                    snake.push(ch.to_ascii_lowercase());
                }
                snake
            }
            Self::ScreamingSnake => Self::Snake.apply_to_variant(variant).to_ascii_uppercase(),
            Self::Kebab => Self::Snake.apply_to_variant(variant).replace('_', "-"),
            Self::ScreamingKebab => Self::ScreamingSnake.apply_to_variant(variant).replace('_', "-"),
        }
    }

    /// Fields are written in snake_case.
    fn apply_to_field(self, field: &str) -> String {
        match self {
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal => {
                let mut pascal = String::new();
                let mut capitalize = true;
                for ch in field.chars() {
                    if ch == '_' { capitalize = true; }
                    else if capitalize { pascal.push(ch.to_ascii_uppercase()); capitalize = false; }
                    else { pascal.push(ch); }
                }
                pascal
            }
            Self::Camel => {
                let pascal = Self::Pascal.apply_to_field(field);
                pascal[..1].to_ascii_lowercase() + &pascal[1..]
            }
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => Self::ScreamingSnake.apply_to_field(field).replace('_', "-"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_defaults_to_short_rust_name() {
        let input = syn::parse_quote! {
            #[schema(database)]
            struct UserCredentials { token: String }
        };
        let output = expand_with_path(input, quote!(::flux::schema)).unwrap().to_string();
        assert!(output.contains("\"UserCredentials\" . to_owned ()"));
        assert!(!output.contains("type_name :: < Self >"));
        assert!(output.contains("type_name :: < UserCredentials >"));
    }

    #[test]
    fn schema_rejects_duplicate_serialized_variant_names() {
        let input = syn::parse_quote! {
            #[serde(tag = "kind")]
            enum State {
                #[serde(rename = "same")]
                First,
                #[serde(rename = "same")]
                Second,
            }
        };
        let error = expand_with_path(input, quote!(::flux::schema)).unwrap_err();
        assert!(error.to_string().contains("Duplicate or empty"));
    }

    #[test]
    fn schema_emits_complete_identity_metadata() {
        let input = syn::parse_quote! {
            #[schema(wire, rename_from = "OldName")]
            struct Current {
                #[schema(id = "693c4a43-d608-4a87-a79a-5629f0a1fa26")]
                name: String,
            }
        };
        let output = expand_with_path(input, quote!(::flux::schema)).unwrap().to_string();
        for expected in ["rust_type", "rename_from", "subject", "uuid", "SchemaValueType"] {
            assert!(output.contains(expected), "Missing {expected}");
        }
    }

    #[test]
    fn rename_all_matches_serde_and_explicit_renames_win() {
        let input = syn::parse_quote! {
            #[serde(rename_all = "camelCase")]
            struct Vote { created_at: String, #[serde(rename = "kind")] r#type: String, voter: String }
        };
        let output = expand_with_path(input, quote!(::flux::schema)).unwrap().to_string();
        for expected in ["\"createdAt\"", "\"kind\"", "\"voter\""] { assert!(output.contains(expected), "Missing {expected}"); }
        assert!(!output.contains("\"created_at\""));
        for (rule, field, variant) in [("lowercase", "created_at", "readyforvote"), ("UPPERCASE", "CREATED_AT", "READYFORVOTE"),
            ("PascalCase", "CreatedAt", "ReadyForVote"), ("camelCase", "createdAt", "readyForVote"), ("snake_case", "created_at", "ready_for_vote"),
            ("SCREAMING_SNAKE_CASE", "CREATED_AT", "READY_FOR_VOTE"), ("kebab-case", "created-at", "ready-for-vote"),
            ("SCREAMING-KEBAB-CASE", "CREATED-AT", "READY-FOR-VOTE")] {
            let rule = RenameRule::parse(rule).unwrap();
            assert_eq!((rule.apply_to_field("created_at").as_str(), rule.apply_to_variant("ReadyForVote").as_str()), (field, variant));
        }
        let unknown: DeriveInput = syn::parse_quote! { #[serde(rename_all = "Title Case")] struct A { b: String } };
        assert!(expand_with_path(unknown, quote!(::flux::schema)).is_err());
    }
}
