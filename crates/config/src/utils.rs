use anyhow::anyhow;
use starlark::values::{Value, list::ListRef};
use strata_core::resource::ResourceId;

/// Parses a Starlark `depends_on` list into resource identifiers.
///
/// An omitted value produces an empty dependency list. Every supplied entry
/// must be a string containing a resource or data-source address.
pub fn parse_dependencies(value: Value<'_>) -> anyhow::Result<Vec<ResourceId>> {
    if value.is_none() {
        return Ok(Vec::new());
    }

    let list = ListRef::from_value(value)
        .ok_or_else(|| anyhow!("`depends_on` must be a list of addresses."))?;

    list.iter()
        .map(|value| {
            value
                .unpack_str()
                .map(|address| ResourceId(address.to_owned()))
                .ok_or_else(|| anyhow!("`depends_on` entries must be addresses."))
        })
        .collect()
}
