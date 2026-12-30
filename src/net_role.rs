//! Net role classification: what a net *is*, decided from its name.
//!

/// What a net *is*, decided from its name before layout/parsing runs.
///
/// Rails and ground never enter native's layering graph (they connect
/// nearly everything, so leaving them in would make every symbol adjacent
/// to every other symbol and destroy the signal structure the drawing is
/// supposed to show), and a single-pin rail/ground net is a legitimate
/// endpoint (a lone consumer on a supply rail) rather than a floating stub
/// — unlike a single-pin `Signal` net, which always is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NetRole {
    Ground,
    Rail,
    Signal,
}

impl NetRole {
    pub fn is_power(self) -> bool {
        matches!(self, NetRole::Ground | NetRole::Rail)
    }

    /// Ground specifically, NOT `Rail` — callers that need to treat a
    /// promiscuous ground net differently from an ordinary supply rail
    /// (e.g. excluding it from comembership predicates while still
    /// treating VCC/+3V3/etc. as candidates) want this, not `is_power`.
    pub fn is_ground(self) -> bool {
        matches!(self, NetRole::Ground)
    }
}

/// Classify a net by name. Deliberately name-based (callers often have no
/// other signal to go on at the point they need this) — the SAME rule the
/// wiring pass, the planner parser, and the eval's ERC exemption all use,
/// so placement, wiring, parsing, and grading never disagree about what a
/// rail is.
pub fn classify_net_role(name: &str) -> NetRole {
    let trimmed = name.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.is_empty() {
        return NetRole::Signal;
    }
    if upper == "GND"
        || upper == "AGND"
        || upper == "DGND"
        || upper == "PGND"
        || upper == "GROUND"
        || upper == "VSS"
        || upper == "VSSA"
        || upper == "VSSD"
        || upper == "AVSS"
        || upper == "DVSS"
        || upper == "EARTH"
        || upper.starts_with("GND_")
    {
        return NetRole::Ground;
    }
    if upper == "VCC"
        || upper == "VDD"
        || upper == "VBUS"
        || upper == "VIN"
        || upper == "VOUT"
        || upper == "VBAT"
        || upper == "VREF"
        || upper.starts_with("VCC")
        || upper.starts_with("VDD")
        || upper.starts_with('+')
        || upper.starts_with("-V")
    {
        return NetRole::Rail;
    }
    // `3V3`, `5V`, `1V8`, `12V`, `V12`: a digit-led (or `V`-prefixed
    // digit-led) name whose only letter is `V`.
    let mut has_digit = false;
    let mut only_v_letters = true;
    for ch in upper.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch.is_ascii_alphabetic() {
            only_v_letters &= ch == 'V';
        } else if ch != '_' && ch != '.' {
            only_v_letters = false;
        }
    }
    if has_digit && only_v_letters && upper.contains('V') {
        return NetRole::Rail;
    }
    NetRole::Signal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_net_role_matches_documented_examples() {
        for name in [
            "GND",
            "AGND",
            "DGND",
            "PGND",
            "GROUND",
            "VSS",
            "VSSA",
            "VSSD",
            "AVSS",
            "DVSS",
            "EARTH",
            "GND_SHIELD",
        ] {
            assert_eq!(
                classify_net_role(name),
                NetRole::Ground,
                "{name} should be Ground"
            );
        }
        for name in [
            "VCC", "VDD", "VBUS", "VIN", "VOUT", "VBAT", "VREF", "+3V3", "+5V", "VCC_3V3",
        ] {
            assert_eq!(
                classify_net_role(name),
                NetRole::Rail,
                "{name} should be Rail"
            );
        }
        for name in ["3V3", "5V", "1V8", "12V", "V12"] {
            assert_eq!(
                classify_net_role(name),
                NetRole::Rail,
                "{name} (digit-led, only-V-letters) should be Rail"
            );
        }
        for name in ["SDA", "SCL", "CANH", "CANL", "MID", "DIV_MID", "N$1", ""] {
            assert_eq!(
                classify_net_role(name),
                NetRole::Signal,
                "{name} should be Signal"
            );
        }
        // Lowercase / mixed case must classify the same as uppercase.
        assert_eq!(classify_net_role("gnd"), NetRole::Ground);
        assert_eq!(classify_net_role("v12"), NetRole::Rail);
    }

    #[test]
    fn is_power_and_is_ground() {
        assert!(NetRole::Ground.is_power());
        assert!(NetRole::Rail.is_power());
        assert!(!NetRole::Signal.is_power());
        assert!(NetRole::Ground.is_ground());
        assert!(!NetRole::Rail.is_ground());
        assert!(!NetRole::Signal.is_ground());
    }
}
