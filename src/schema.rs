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
                let mut name = LitStr::new(&variant.ident.to_string(), variant.ident.span());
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
        let mut serialized = LitStr::new(&name.to_string().trim_start_matches("r#"), name.span());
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
}