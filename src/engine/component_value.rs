//! Default component values and field placeholders (schematic EDA conventions).

/// Default **Value** field when placing a library symbol (before user edit).
pub fn default_value_for_library_id(symbol_id: &str) -> String {
    if let Some(sym) = symbol_id.rsplit(':').next() {
        if let Some(from_lib) = default_from_short_name(sym) {
            return from_lib;
        }
    }
    default_from_short_name(symbol_id).unwrap_or_else(|| "???".to_string())
}

fn default_from_short_name(short: &str) -> Option<String> {
    let upper = short.to_ascii_uppercase();
    if upper == "R" || upper.starts_with("R_") {
        return Some("R".into());
    }
    if upper == "C" || upper.starts_with("C_") {
        return Some("C".into());
    }
    if upper == "L" || upper.starts_with("L_") {
        return Some("L".into());
    }
    if upper == "D" || upper.starts_with("LED") {
        return Some(if upper.contains("LED") {
            "LED".into()
        } else {
            "D".into()
        });
    }
    if upper.starts_with("SW_") || upper == "SW" {
        return Some("SW".into());
    }
    if upper.starts_with("CONN_") {
        return Some("Conn".into());
    }
    if upper.len() <= 16 && short.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Some(short.to_string());
    }
    None
}

/// Inspector placeholder hint by refdes prefix letter.
pub fn value_placeholder_for_prefix(prefix: &str) -> &'static str {
    match prefix {
        "R" => "e.g. 10k, 4.7k",
        "C" => "e.g. 100n, 10u",
        "L" => "e.g. 10uH, 1mH",
        "D" => "e.g. 1N4148",
        "Q" => "e.g. 2N7002",
        "U" => "part value / IC name",
        "J" => "e.g. Conn_01x04",
        "SW" => "e.g. SW_SPST",
        _ => "component value",
    }
}

/// Normalize the editable Value field for common universal components.
///
/// The result remains an ordinary schematic string (and therefore survives
/// existing persistence, BOM, AI edit, and KiCad export paths), but ambiguous
/// unitless capacitor/inductor values are rejected instead of being silently
/// guessed.
pub fn normalize_component_value(prefix: &str, input: &str) -> Result<String, String> {
    let raw = input.trim().replace(['µ', 'μ'], "u");
    if raw.is_empty() {
        return Err("Value cannot be empty".into());
    }
    // Datasheets, BOMs, and generated plans commonly spell a passive as
    // `value/rating` (for example `100uF/25V` or `10uH/2A`). The rating is
    // metadata, not part of the electrical Value field.
    let electrical = passive_value_before_rating(&raw)?;
    match prefix.to_ascii_uppercase().as_str() {
        "R" => normalize_passive(electrical, 'R', &["ohm", "OHM", "Ω"], true),
        "C" => normalize_passive(electrical, 'C', &["F", "f"], false),
        "L" => normalize_passive(electrical, 'L', &["H", "h"], false),
        _ => Ok(raw),
    }
}

fn passive_value_before_rating(raw: &str) -> Result<&str, String> {
    let Some((value, rating)) = raw.split_once('/') else {
        return Ok(raw);
    };
    let value = value.trim();
    let rating = rating.trim();
    if value.is_empty() || rating.is_empty() || rating.contains('/') {
        return Err(format!("Invalid passive value `{raw}`"));
    }
    Ok(value)
}

fn normalize_passive(
    raw: &str,
    kind: char,
    unit_suffixes: &[&str],
    allow_unitless: bool,
) -> Result<String, String> {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let without_unit = unit_suffixes
        .iter()
        .find_map(|suffix| compact.strip_suffix(suffix))
        .unwrap_or(&compact);
    if without_unit.is_empty() {
        return Err(format!("{kind} value needs a number"));
    }

    // IEC embedded multiplier notation: 4R7, 4K7, 2M2, 4n7, 1u0.
    if let Some((index, marker)) = without_unit.char_indices().find(|(_, c)| {
        matches!(
            c,
            'R' | 'r' | 'K' | 'k' | 'M' | 'm' | 'U' | 'u' | 'N' | 'n' | 'P' | 'p'
        )
    }) {
        let left = &without_unit[..index];
        let right = &without_unit[index + marker.len_utf8()..];
        if !left.is_empty()
            && !right.is_empty()
            && left.chars().all(|c| c.is_ascii_digit())
            && right.chars().all(|c| c.is_ascii_digit())
        {
            let suffix = canonical_multiplier(marker, kind)?;
            return Ok(format!("{left}.{right}{suffix}"));
        }
    }

    let (number, suffix) = match without_unit.chars().last() {
        Some(c) if c.is_ascii_alphabetic() => {
            (&without_unit[..without_unit.len() - c.len_utf8()], Some(c))
        }
        _ => (without_unit, None),
    };
    if number.parse::<f64>().is_err() || number.starts_with('-') {
        return Err(format!("Invalid {kind} value `{raw}`"));
    }
    let suffix = match suffix {
        Some(marker) => canonical_multiplier(marker, kind)?,
        None if allow_unitless || compact.len() != without_unit.len() => "",
        None => {
            return Err(format!(
                "{kind} value `{raw}` is ambiguous; include an SI prefix or unit"
            ))
        }
    };
    Ok(format!("{number}{suffix}"))
}

fn canonical_multiplier(marker: char, kind: char) -> Result<&'static str, String> {
    match marker {
        'R' | 'r' if kind == 'R' => Ok(""),
        'K' | 'k' => Ok("k"),
        'M' if kind == 'R' => Ok("M"),
        'm' if kind != 'R' => Ok("m"),
        'U' | 'u' if kind != 'R' => Ok("u"),
        'N' | 'n' if kind != 'R' => Ok("n"),
        'P' | 'p' if kind != 'R' => Ok("p"),
        _ => Err(format!("Invalid SI prefix `{marker}` for {kind}")),
    }
}

/// Canonicalize a power/ground net name and reject names that cannot safely
/// serve as an electrical net identifier.
pub fn normalize_power_name(input: &str) -> Result<String, String> {
    let mut name = input.trim().to_ascii_uppercase().replace(' ', "");
    name = name.trim_start_matches('+').to_string();
    if matches!(name.as_str(), "GROUND" | "0V" | "0V0") {
        return Ok("GND".into());
    }
    if let Some(value) = name.strip_suffix('V') {
        if let Ok(volts) = value.parse::<f64>() {
            return Ok(decimal_voltage_name(volts));
        }
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/'))
    {
        return Err("Power name must use letters, digits, `_`, `-`, or `/`".into());
    }
    Ok(name)
}

fn decimal_voltage_name(volts: f64) -> String {
    if volts == 0.0 {
        return "GND".into();
    }
    let rendered = format!("{volts:.3}");
    let trimmed = rendered.trim_end_matches('0').trim_end_matches('.');
    if let Some((whole, fraction)) = trimmed.split_once('.') {
        format!("{whole}V{fraction}")
    } else {
        format!("{trimmed}V")
    }
}

pub fn voltage_from_power_name(name: &str) -> Option<f64> {
    let canonical = normalize_power_name(name).ok()?;
    if canonical == "GND" {
        return Some(0.0);
    }
    let (whole, fraction) = canonical.split_once('V')?;
    let numeric = if fraction.is_empty() {
        whole.to_string()
    } else {
        format!("{whole}.{fraction}")
    };
    numeric.parse().ok()
}

pub fn common_property_fields(prefix: &str) -> &'static [(&'static str, &'static str)] {
    match prefix.to_ascii_uppercase().as_str() {
        "R" => &[
            ("Tolerance", "e.g. 1%"),
            ("Power rating", "e.g. 0.25W"),
            ("Technology", "thick film, wirewound…"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
        "C" => &[
            ("Tolerance", "e.g. 10%"),
            ("Voltage rating", "e.g. 25V"),
            ("Dielectric", "e.g. X7R"),
            ("Polarity", "polarized / non-polarized"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
        "L" => &[
            ("Tolerance", "e.g. 20%"),
            ("Current rating", "e.g. 1.5A"),
            ("DCR", "e.g. 120mΩ"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
        "D" => &[
            ("Type", "rectifier, Zener, LED…"),
            ("Voltage rating", "e.g. 60V"),
            ("Current rating", "e.g. 200mA"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
        "J" => &[
            ("Type", "header, receptacle…"),
            ("Voltage rating", "e.g. 30V"),
            ("Current rating", "e.g. 1A"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
        _ => &[
            ("Type", "Component type"),
            ("Manufacturer", "Manufacturer"),
            ("MPN", "Manufacturer part number"),
            ("Datasheet", "https://…"),
        ],
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstanceFieldUpdate {
    Value(String),
    Footprint(Option<String>),
    Custom { key: String, value: Option<String> },
}

/// Shared field gate for AI `SetInstanceField` operations. The UI uses the
/// same value normalizer, so human and agent edits cannot disagree about what
/// a passive value means.
pub fn normalize_instance_field(
    prefix: &str,
    field: &str,
    value: &str,
) -> Result<InstanceFieldUpdate, String> {
    if field.eq_ignore_ascii_case("value") {
        return normalize_component_value(prefix, value).map(InstanceFieldUpdate::Value);
    }
    if field.eq_ignore_ascii_case("footprint") {
        let value = value.trim();
        return Ok(InstanceFieldUpdate::Footprint(
            (!value.is_empty()).then(|| value.to_string()),
        ));
    }
    let key = field.trim();
    if key.is_empty() || key.starts_with("tokito_") {
        return Err("Component property name is empty or reserved".into());
    }
    let value = value.trim();
    Ok(InstanceFieldUpdate::Custom {
        key: key.to_string(),
        value: (!value.is_empty()).then(|| value.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_component_value, normalize_instance_field, normalize_power_name,
        voltage_from_power_name, InstanceFieldUpdate,
    };

    #[test]
    fn passive_values_are_unit_aware_and_canonical_741() {
        assert_eq!(normalize_component_value("R", "4K7").unwrap(), "4.7k");
        assert_eq!(normalize_component_value("R", "10 kΩ").unwrap(), "10k");
        assert_eq!(normalize_component_value("C", "100 nF").unwrap(), "100n");
        assert_eq!(normalize_component_value("C", "4n7").unwrap(), "4.7n");
        assert_eq!(normalize_component_value("L", "10 uH").unwrap(), "10u");
        assert_eq!(normalize_component_value("C", "100uF/25V").unwrap(), "100u");
        assert_eq!(
            normalize_component_value("C", "100uF / 16V").unwrap(),
            "100u"
        );
        assert_eq!(normalize_component_value("L", "10uH/2A").unwrap(), "10u");
        assert_eq!(normalize_component_value("R", "10k/0.25W").unwrap(), "10k");
        assert!(normalize_component_value("C", "100uF/").is_err());
        assert!(normalize_component_value("C", "100").is_err());
        assert!(normalize_component_value("L", "10").is_err());
        assert!(normalize_component_value("R", "ten k").is_err());
    }

    #[test]
    fn power_names_normalize_with_voltage_metadata_741() {
        assert_eq!(normalize_power_name(" ground ").unwrap(), "GND");
        assert_eq!(normalize_power_name("+3.3V").unwrap(), "3V3");
        assert_eq!(normalize_power_name("5V").unwrap(), "5V");
        assert_eq!(voltage_from_power_name("3V3"), Some(3.3));
        assert_eq!(voltage_from_power_name("GND"), Some(0.0));
        assert!(normalize_power_name("5 V!").is_err());
    }

    #[test]
    fn ai_instance_fields_use_the_same_typed_gate_741() {
        assert_eq!(
            normalize_instance_field("R", "Value", "4K7").unwrap(),
            InstanceFieldUpdate::Value("4.7k".into())
        );
        assert_eq!(
            normalize_instance_field("R", "Tolerance", " 1% ").unwrap(),
            InstanceFieldUpdate::Custom {
                key: "Tolerance".into(),
                value: Some("1%".into())
            }
        );
        assert!(normalize_instance_field("C", "Value", "100").is_err());
        assert!(normalize_instance_field("R", "tokito_internal", "x").is_err());
    }
}
