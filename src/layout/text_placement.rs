//! Where a piece of sheet text sits, shared by the canvas, the SVG and PDF
//! plots and the KiCad import and export.
//!
//! A field keeps the placement its source file gave it in the symbol's own
//! frame, the way KiCad keeps it. The symbol's mirror and rotation then carry
//! the field along. KiCad never draws sheet text upside down: an odd quarter
//! turn reads bottom to top and everything else reads left to right.

use std::collections::BTreeMap;
use std::ops::Bound::{Included, Unbounded};

use crate::models::{MirrorMode, TextHAlign, TextLayout, TextVAlign};

/// Prefix of the `fields` entries that hold a [`FieldPlacement`]. `tokito_`
/// entries are private: no export, comparison or BOM shows them as fields.
pub const FIELD_PLACEMENT_PREFIX: &str = "tokito_field:";

/// A symbol field's placement before the symbol's mirror and rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldPlacement {
    /// Offset from the symbol origin in mm, Y down.
    pub offset_mm: [f64; 2],
    /// Counter-clockwise quarter turns, 0 to 3.
    pub turns: u8,
    pub h: TextHAlign,
    pub v: TextVAlign,
    pub height_mm: f64,
    pub visible: bool,
}

/// Text ready to draw, in sheet axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacedText {
    /// Offset from the owner's position in mm, Y down.
    pub offset_mm: [f64; 2],
    /// Reads bottom to top instead of left to right.
    pub vertical: bool,
    pub h: TextHAlign,
    pub v: TextVAlign,
    pub height_mm: f64,
}

fn quarter_turns(degrees: f64) -> i64 {
    ((degrees / 90.0).round() as i64).rem_euclid(4)
}

fn clockwise([x, y]: [f64; 2], turns: i64) -> [f64; 2] {
    match turns.rem_euclid(4) {
        1 => [-y, x],
        2 => [-x, -y],
        3 => [y, -x],
        _ => [x, y],
    }
}

fn mirrored([x, y]: [f64; 2], mirror: MirrorMode) -> [f64; 2] {
    match mirror {
        MirrorMode::None => [x, y],
        MirrorMode::X => [x, -y],
        MirrorMode::Y => [-x, y],
    }
}

fn symbol_to_sheet(v: [f64; 2], rotation_deg: f64, mirror: MirrorMode) -> [f64; 2] {
    clockwise(mirrored(v, mirror), quarter_turns(rotation_deg))
}

fn sheet_to_symbol(v: [f64; 2], rotation_deg: f64, mirror: MirrorMode) -> [f64; 2] {
    mirrored(clockwise(v, -quarter_turns(rotation_deg)), mirror)
}

/// Ten nanometres, finer than the 0.1 um KiCad writes.
fn rounded(mm: f64) -> f64 {
    let value = (mm * 1e5).round() / 1e5;
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

impl FieldPlacement {
    /// From a field's offset on the sheet and its stored angle.
    pub fn from_sheet(
        sheet_offset_mm: [f64; 2],
        angle_deg: f64,
        layout: TextLayout,
        visible: bool,
        rotation_deg: f64,
        mirror: MirrorMode,
    ) -> Self {
        Self {
            offset_mm: sheet_to_symbol(sheet_offset_mm, rotation_deg, mirror).map(rounded),
            turns: quarter_turns(angle_deg) as u8,
            h: layout.h,
            v: layout.v,
            height_mm: layout.height_mm(),
            visible,
        }
    }

    pub fn key(name: &str) -> String {
        format!("{FIELD_PLACEMENT_PREFIX}{name}")
    }

    /// The placement stored for `name`. An unreadable entry counts as absent.
    pub fn read(fields: &BTreeMap<String, String>, name: &str) -> Option<Self> {
        Self::decode(fields.get(&Self::key(name))?)
    }

    pub fn encode(&self) -> String {
        let h = match self.h {
            TextHAlign::Left => "left",
            TextHAlign::Center => "center",
            TextHAlign::Right => "right",
        };
        let v = match self.v {
            TextVAlign::Top => "top",
            TextVAlign::Center => "center",
            TextVAlign::Bottom => "bottom",
        };
        let shown = if self.visible { "visible" } else { "hidden" };
        let [x, y] = self.offset_mm;
        format!("{x} {y} {} {h} {v} {} {shown}", self.turns, self.height_mm)
    }

    fn decode(text: &str) -> Option<Self> {
        let mut parts = text.split_ascii_whitespace();
        let number = |parts: &mut std::str::SplitAsciiWhitespace<'_>| {
            parts
                .next()?
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        };
        let offset_mm = [number(&mut parts)?, number(&mut parts)?];
        let turns = parts.next()?.parse().ok().filter(|turns| *turns < 4)?;
        let h = match parts.next()? {
            "left" => TextHAlign::Left,
            "center" => TextHAlign::Center,
            "right" => TextHAlign::Right,
            _ => return None,
        };
        let v = match parts.next()? {
            "top" => TextVAlign::Top,
            "center" => TextVAlign::Center,
            "bottom" => TextVAlign::Bottom,
            _ => return None,
        };
        let height_mm = number(&mut parts).filter(|height| *height > 0.0)?;
        let visible = match parts.next()? {
            "visible" => true,
            "hidden" => false,
            _ => return None,
        };
        parts.next().is_none().then_some(Self {
            offset_mm,
            turns,
            h,
            v,
            height_mm,
            visible,
        })
    }

    pub fn place(&self, rotation_deg: f64, mirror: MirrorMode) -> PlacedText {
        let to_sheet = |v| symbol_to_sheet(v, rotation_deg, mirror);
        let turns = -i64::from(self.turns);
        // The text box extends from its anchor along these two directions.
        let along = to_sheet(clockwise([1.0, 0.0], turns));
        let down = to_sheet(clockwise([0.0, 1.0], turns));
        let vertical = along[0].abs() < 0.5;
        let (reading, below) = reading_axes(vertical);
        let reversed = |a: [f64; 2], b: [f64; 2]| a[0] * b[0] + a[1] * b[1] < 0.0;
        PlacedText {
            offset_mm: to_sheet(self.offset_mm),
            vertical,
            h: match self.h {
                TextHAlign::Left if reversed(along, reading) => TextHAlign::Right,
                TextHAlign::Right if reversed(along, reading) => TextHAlign::Left,
                h => h,
            },
            v: match self.v {
                TextVAlign::Top if reversed(down, below) => TextVAlign::Bottom,
                TextVAlign::Bottom if reversed(down, below) => TextVAlign::Top,
                v => v,
            },
            height_mm: self.height_mm,
        }
    }
}

/// The directions text runs and its lines stack, in sheet axes.
fn reading_axes(vertical: bool) -> ([f64; 2], [f64; 2]) {
    if vertical {
        ([0.0, -1.0], [1.0, 0.0])
    } else {
        ([1.0, 0.0], [0.0, 1.0])
    }
}

impl PlacedText {
    /// A free-standing text item. Its justification is not mirrored by a half
    /// turn, because KiCad draws 180 as 0 and 270 as 90.
    pub fn sheet_text(rotation_deg: f64, layout: Option<TextLayout>) -> Self {
        let layout = layout.unwrap_or_default();
        Self {
            offset_mm: [0.0, 0.0],
            vertical: quarter_turns(rotation_deg) % 2 == 1,
            h: layout.h,
            v: layout.v,
            height_mm: layout.height_mm(),
        }
    }

    /// From the anchor to the centre of a text box `length` long and `height`
    /// high, in the caller's units.
    pub fn center_shift(&self, length: f64, height: f64) -> [f64; 2] {
        let (reading, below) = reading_axes(self.vertical);
        let along = match self.h {
            TextHAlign::Left => length / 2.0,
            TextHAlign::Center => 0.0,
            TextHAlign::Right => -length / 2.0,
        };
        let across = match self.v {
            TextVAlign::Top => height / 2.0,
            TextVAlign::Center => 0.0,
            TextVAlign::Bottom => -height / 2.0,
        };
        [
            reading[0] * along + below[0] * across,
            reading[1] * along + below[1] * across,
        ]
    }
}

/// What a symbol's fields say, for drawing.
#[derive(Debug, Clone, Copy)]
pub struct SymbolFieldText<'a> {
    pub reference: &'a str,
    pub value: &'a str,
    pub footprint: Option<&'a str>,
    pub fields: &'a BTreeMap<String, String>,
}

impl<'a> SymbolFieldText<'a> {
    /// The visible fields that have a stored placement.
    pub fn placed(self) -> impl Iterator<Item = (&'a str, FieldPlacement)> {
        self.fields
            .range::<str, _>((Included(FIELD_PLACEMENT_PREFIX), Unbounded))
            .map_while(|(key, entry)| Some((key.strip_prefix(FIELD_PLACEMENT_PREFIX)?, entry)))
            .filter_map(move |(name, entry)| {
                let placement = FieldPlacement::decode(entry).filter(|p| p.visible)?;
                let text = match name {
                    "Reference" => self.reference,
                    "Value" => self.value,
                    "Footprint" => self.footprint?,
                    _ => self.fields.get(name)?,
                };
                // A lone tilde is how KiCad writes an empty field.
                (!matches!(text.trim(), "" | "~")).then_some((text, placement))
            })
    }

    /// Reference and Value, each blank when a stored placement, visible or
    /// hidden, already decides how to draw it.
    pub fn unplaced(self) -> (&'a str, &'a str) {
        let rest = |name, text| match FieldPlacement::read(self.fields, name) {
            Some(_) => "",
            None => text,
        };
        (rest("Reference", self.reference), rest("Value", self.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(turns: u8, h: TextHAlign, v: TextVAlign) -> FieldPlacement {
        FieldPlacement {
            offset_mm: [3.0, -4.0],
            turns,
            h,
            v,
            height_mm: 1.27,
            visible: true,
        }
    }

    const MIRRORS: [MirrorMode; 3] = [MirrorMode::None, MirrorMode::X, MirrorMode::Y];
    const TURNS: [f64; 4] = [0.0, 90.0, 180.0, 270.0];

    /// Measured from the ink of `kicad-cli sch export svg` 10.0.8: a Reference
    /// with `(justify left bottom)`. The columns are the file's symbol angle
    /// and mirror, the field angle, then whether the text is vertical and on
    /// which side of its anchor the ink centre falls.
    #[test]
    fn justified_fields_land_where_kicad_draws_them() {
        use MirrorMode::{None as N, X, Y};
        let cases: [(u16, MirrorMode, u16, bool, [i32; 2]); 48] = [
            (0, N, 0, false, [1, -1]),
            (0, N, 90, true, [-1, -1]),
            (0, N, 180, false, [-1, 1]),
            (0, N, 270, true, [1, 1]),
            (90, N, 0, true, [-1, -1]),
            (90, N, 90, false, [-1, 1]),
            (90, N, 180, true, [1, 1]),
            (90, N, 270, false, [1, -1]),
            (180, N, 0, false, [-1, 1]),
            (180, N, 90, true, [1, 1]),
            (180, N, 180, false, [1, -1]),
            (180, N, 270, true, [-1, -1]),
            (270, N, 0, true, [1, 1]),
            (270, N, 90, false, [1, -1]),
            (270, N, 180, true, [-1, -1]),
            (270, N, 270, false, [-1, 1]),
            (0, X, 0, false, [1, 1]),
            (0, X, 90, true, [-1, 1]),
            (0, X, 180, false, [-1, -1]),
            (0, X, 270, true, [1, -1]),
            (90, X, 0, true, [-1, 1]),
            (90, X, 90, false, [-1, -1]),
            (90, X, 180, true, [1, -1]),
            (90, X, 270, false, [1, 1]),
            (180, X, 0, false, [-1, -1]),
            (180, X, 90, true, [1, -1]),
            (180, X, 180, false, [1, 1]),
            (180, X, 270, true, [-1, 1]),
            (270, X, 0, true, [1, -1]),
            (270, X, 90, false, [1, 1]),
            (270, X, 180, true, [-1, 1]),
            (270, X, 270, false, [-1, -1]),
            (0, Y, 0, false, [-1, -1]),
            (0, Y, 90, true, [1, -1]),
            (0, Y, 180, false, [1, 1]),
            (0, Y, 270, true, [-1, 1]),
            (90, Y, 0, true, [1, -1]),
            (90, Y, 90, false, [1, 1]),
            (90, Y, 180, true, [-1, 1]),
            (90, Y, 270, false, [-1, -1]),
            (180, Y, 0, false, [1, 1]),
            (180, Y, 90, true, [-1, 1]),
            (180, Y, 180, false, [-1, -1]),
            (180, Y, 270, true, [1, -1]),
            (270, Y, 0, true, [-1, 1]),
            (270, Y, 90, false, [-1, -1]),
            (270, Y, 180, true, [1, -1]),
            (270, Y, 270, false, [1, 1]),
        ];
        for (kicad_deg, mirror, angle, vertical, side) in cases {
            let rotation = match mirror {
                N => -f64::from(kicad_deg),
                X | Y => f64::from(kicad_deg),
            };
            let text = field((angle / 90) as u8, TextHAlign::Left, TextVAlign::Bottom)
                .place(rotation, mirror);
            let shift = text.center_shift(8.0, 2.0).map(|d| d.signum() as i32);
            assert_eq!(
                (text.vertical, shift),
                (vertical, side),
                "symbol {kicad_deg} {mirror:?}, field {angle}"
            );
        }
    }

    #[test]
    fn every_orientation_restores_the_sheet_position() {
        for rotation in TURNS {
            for mirror in MIRRORS {
                let placement = FieldPlacement::from_sheet(
                    [7.62, -1.905],
                    90.0,
                    TextLayout::default(),
                    true,
                    rotation,
                    mirror,
                );
                assert_eq!(placement.place(rotation, mirror).offset_mm, [7.62, -1.905]);
                let saved = BTreeMap::from([(FieldPlacement::key("Value"), placement.encode())]);
                assert_eq!(FieldPlacement::read(&saved, "Value"), Some(placement));
            }
        }
    }

    #[test]
    fn unreadable_placements_count_as_absent() {
        for text in [
            "",
            "1 2 0 left top 1.27",
            "1 2 4 left top 1.27 visible",
            "NaN 2 0 left top 1.27 visible",
            "1 2 0 left top 0 visible",
            "1 2 0 left top 1.27 visible extra",
        ] {
            assert_eq!(FieldPlacement::decode(text), None, "{text:?}");
        }
    }

    #[test]
    fn only_visible_source_fields_are_drawn() {
        let shown = field(0, TextHAlign::Left, TextVAlign::Center);
        let hidden = FieldPlacement {
            visible: false,
            ..shown
        };
        let fields = BTreeMap::from([
            (FieldPlacement::key("Reference"), hidden.encode()),
            (FieldPlacement::key("Tolerance"), shown.encode()),
            (FieldPlacement::key("Deleted"), shown.encode()),
            (FieldPlacement::key("Datasheet"), shown.encode()),
            ("Tolerance".into(), "1%".into()),
            ("Datasheet".into(), "~".into()),
            ("MPN".into(), "not placed".into()),
            ("tokito_pin_name:1".into(), "A".into()),
        ]);
        let text = SymbolFieldText {
            reference: "R1",
            value: "10k",
            footprint: None,
            fields: &fields,
        };
        assert_eq!(text.placed().collect::<Vec<_>>(), [("1%", shown)]);
        assert_eq!(text.unplaced(), ("", "10k"));
    }

    #[test]
    fn sheet_text_turns_like_kicad_and_stays_upright() {
        for (rotation, vertical) in [(0.0, false), (90.0, true), (180.0, false), (270.0, true)] {
            let text = PlacedText::sheet_text(rotation, None);
            assert_eq!(text.vertical, vertical);
            let expected = if vertical { [1.0, -4.0] } else { [4.0, 1.0] };
            assert_eq!(text.center_shift(8.0, 2.0), expected, "{rotation}");
        }
    }
}
