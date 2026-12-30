use std::collections::BTreeMap;
use uuid::Uuid;

/// Hidden symbol field stamped wherever a link is made (every save, on each
/// symbol it resolves; catalog and AI placements; swaps):
/// `"<part id>:<hash of the symbol's MPN / manufacturer fields>"`. It
/// records what the procurement fields said when the link was made, so the
/// decision table (module docs) can tell a *new choice* (the link is newer:
/// it wins and the fields are rewritten) from a *field edit* (the hash no
/// longer matches). `tokito_` fields are hidden from the inspector and KiCad
/// export.
pub const BOM_LINK_FIELD: &str = "tokito_bom_link";

/// Whether a save may write this symbol field (the desktop adopts exactly
/// these from a save's publication): procurement fields and the link stamp.
pub fn is_save_managed_field(key: &str) -> bool {
    key == BOM_LINK_FIELD || is_procurement_key(key)
}

fn is_procurement_key(key: &str) -> bool {
    let key = normalize_field_key(key);
    MPN_FIELD_KEYS
        .iter()
        .chain(MANUFACTURER_FIELD_KEYS)
        .any(|k| normalize_field_key(k) == key)
}

#[doc(hidden)]
pub fn procurement_hash(fields: &BTreeMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = fields
        .iter()
        .filter(|(k, _)| is_procurement_key(k))
        .map(|(k, v)| (normalize_field_key(k), v.trim().to_string()))
        .collect();
    pairs.sort();
    let digest = crate::models::compute_doc_revision(&serde_json::json!(pairs));
    hex::encode(&digest[..8])
}

/// `"<part>:<hash>"`, plus `":mpn"` when the fields carry an MPN: a later
/// edit can then tell an MPN that was cleared (decision table Fields
/// `MPN cleared`) from one that never existed (`no MPN`).
#[doc(hidden)]
pub fn link_signature(part_id: Uuid, fields: &BTreeMap<String, String>) -> String {
    let mpn = if symbol_mpn_field(fields).is_some() {
        ":mpn"
    } else {
        ""
    };
    format!("{part_id}:{}{mpn}", procurement_hash(fields))
}

/// Mark a link a caller just set (an AI swap, a catalog replacement) as a
/// new choice relative to the symbol's current procurement fields: the next
/// save then keeps the link and rewrites MPN fields that disagree with it,
/// instead of reading the old fields as the user's intent.
pub fn stamp_new_link(fields: &mut BTreeMap<String, String>, part_id: Uuid) {
    let stamp = link_signature(part_id, fields);
    fields.insert(BOM_LINK_FIELD.into(), stamp);
}

/// Point a symbol's explicit procurement fields at a part chosen through
/// Tokito ("Replace part", an AI swap): every MPN-like field present gets
/// `mpn`, and the manufacturer field (added when missing) gets
/// `manufacturer`, so the fields and the link name the same part and the
/// resolver keeps the choice. A symbol without an MPN field is left alone —
/// its link alone carries the choice. Returns whether anything changed.
pub fn rewrite_procurement_fields(
    fields: &mut BTreeMap<String, String>,
    mpn: &str,
    manufacturer: &str,
) -> bool {
    let matches = |key: &str, keys: &[&str]| {
        let key = normalize_field_key(key);
        keys.iter().any(|k| normalize_field_key(k) == key)
    };
    let mpn_keys: Vec<String> = fields
        .keys()
        .filter(|k| matches(k, MPN_FIELD_KEYS))
        .cloned()
        .collect();
    if mpn_keys.is_empty() {
        return false;
    }
    let mut changed = false;
    for key in mpn_keys {
        if fields.get(&key).map(String::as_str) != Some(mpn) {
            fields.insert(key, mpn.to_string());
            changed = true;
        }
    }
    let maker_keys: Vec<String> = fields
        .keys()
        .filter(|k| matches(k, MANUFACTURER_FIELD_KEYS))
        .cloned()
        .collect();
    if maker_keys.is_empty() {
        fields.insert("Manufacturer".into(), manufacturer.to_string());
        changed = true;
    }
    for key in maker_keys {
        if fields.get(&key).map(String::as_str) != Some(manufacturer) {
            fields.insert(key, manufacturer.to_string());
            changed = true;
        }
    }
    changed
}

#[doc(hidden)]
pub const MPN_FIELD_KEYS: &[&str] = &[
    "mpn",
    "manufacturer_part_number",
    "manufacturer part number",
    "part_number",
    "part number",
    "partno",
    "pn",
];
#[doc(hidden)]
pub const MANUFACTURER_FIELD_KEYS: &[&str] = &["manufacturer", "mfr", "maker"];

/// The canvas and BOM must agree on aliases, ordering and blank values.
pub fn symbol_mpn_field(fields: &BTreeMap<String, String>) -> Option<&str> {
    first_field(fields, MPN_FIELD_KEYS)
}

#[doc(hidden)]
pub fn first_field<'a>(fields: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    use std::ops::Bound::{Excluded, Included, Unbounded};

    // No procurement alias starts with "tokitopin". Jump over the entire
    // sorted pin metadata block, preserving order for all other keys.
    // Backtick immediately follows underscore in ASCII.
    fields
        .range::<str, _>((Unbounded, Excluded("tokito_pin_")))
        .chain(fields.range::<str, _>((Included("tokito_pin`"), Unbounded)))
        .find_map(|(key, value)| {
            let value = clean_str(Some(value))?;
            keys.iter()
                .any(|candidate| field_key_chars(key).eq(field_key_chars(candidate)))
                .then_some(value)
        })
}

// Compare keys without allocating normalized strings while painting symbols.
fn field_key_chars(key: &str) -> impl Iterator<Item = char> + '_ {
    key.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
}

#[doc(hidden)]
pub fn normalize_field_key(key: &str) -> String {
    field_key_chars(key).collect()
}

fn clean_str(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}
