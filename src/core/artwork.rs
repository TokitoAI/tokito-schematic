//! Sheet artwork: free-standing drawings and pictures on a sheet.
//!
//! Artwork is not electrical. Nothing anchors to it, it joins no net and
//! blocks no route. Its coordinates are whole nanometres, not the sheet's
//! integer world units ([`crate::core::Point`]): a drawing imported from
//! another tool rarely sits on Tokito's grid, and rounding would move it.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::ArtworkId;

/// Nanometres in one world unit (40 units are 1.27 mm).
pub const NM_PER_WORLD: f64 = 31_750.0;

/// Line width of a stroke that names none, 6 mil.
pub const DEFAULT_ARTWORK_WIDTH_NM: u32 = 152_400;

/// A point on the sheet in nanometres, x right and y down.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtPoint {
    pub x_nm: i64,
    pub y_nm: i64,
}

impl ArtPoint {
    pub const fn new(x_nm: i64, y_nm: i64) -> Self {
        Self { x_nm, y_nm }
    }

    /// The same point in the sheet's world units.
    pub fn world(self) -> (f64, f64) {
        (
            self.x_nm as f64 / NM_PER_WORLD,
            self.y_nm as f64 / NM_PER_WORLD,
        )
    }
}

/// An sRGB colour. Opacity is in millionths so documents stay comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub alpha_ppm: u32,
}

impl ArtColor {
    /// Opacity from 0 to 1.
    pub fn alpha(self) -> f64 {
        f64::from(self.alpha_ppm.min(1_000_000)) / 1e6
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtLineStyle {
    /// The drawing's default, a solid line.
    #[default]
    Default,
    Solid,
    Dash,
    Dot,
    DashDot,
    DashDotDot,
}

impl ArtLineStyle {
    /// Alternating drawn and blank lengths, in line widths, as KiCad plots
    /// them with round caps. Empty for a solid line.
    pub fn dash_pattern(self) -> &'static [f64] {
        match self {
            Self::Default | Self::Solid => &[],
            Self::Dash => &[11.0, 4.0],
            Self::Dot => &[0.2, 4.0],
            Self::DashDot => &[11.0, 4.0, 0.2, 4.0],
            Self::DashDotDot => &[11.0, 4.0, 0.2, 4.0, 0.2, 4.0],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtStroke {
    /// 0 is the default width, [`DEFAULT_ARTWORK_WIDTH_NM`].
    #[serde(default)]
    pub width_nm: u32,
    #[serde(default)]
    pub style: ArtLineStyle,
    /// Absent: the theme's drawing colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<ArtColor>,
}

impl ArtStroke {
    /// The drawn line width in world units.
    pub fn width_world(self) -> f64 {
        let nm = match self.width_nm {
            0 => DEFAULT_ARTWORK_WIDTH_NM,
            nm => nm,
        };
        f64::from(nm) / NM_PER_WORLD
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtFill {
    #[default]
    None,
    /// The line's own colour.
    Outline,
    /// The theme's background tint.
    Background,
    Color(ArtColor),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ArtworkShape {
    Polyline(ArtPolyline),
    Image(ArtImage),
}

/// An open chain of straight lines. A fill closes it, the line does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtPolyline {
    pub points: Vec<ArtPoint>,
    #[serde(default)]
    pub stroke: ArtStroke,
    #[serde(default)]
    pub fill: ArtFill,
}

/// A PNG picture, upright, stretched over its size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtImage {
    pub center: ArtPoint,
    pub width_nm: u32,
    pub height_nm: u32,
    /// The PNG file in standard padded base64. Shared, so that undo copies
    /// and repeated pictures do not copy it. Not decoded or checked here:
    /// whoever draws it must bound the decode.
    pub png: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetArtwork {
    pub id: ArtworkId,
    pub shape: ArtworkShape,
}

/// World-space extent: min x, min y, max x, max y.
pub type ArtBounds = (f64, f64, f64, f64);

impl ArtworkShape {
    /// World-space extent, line width included; `None` when nothing would
    /// be drawn.
    pub fn bounds(&self) -> Option<ArtBounds> {
        match self {
            Self::Polyline(line) => {
                if line.points.len() < 2 {
                    return None;
                }
                let half = line.stroke.width_world() / 2.0;
                line.points
                    .iter()
                    .map(|point| point.world())
                    .fold(None, |bounds: Option<ArtBounds>, (x, y)| {
                        let (x0, y0, x1, y1) = bounds.unwrap_or((x, y, x, y));
                        Some((x0.min(x), y0.min(y), x1.max(x), y1.max(y)))
                    })
                    .map(|(x0, y0, x1, y1)| (x0 - half, y0 - half, x1 + half, y1 + half))
            }
            Self::Image(image) => {
                if image.width_nm == 0 || image.height_nm == 0 {
                    return None;
                }
                let (x, y) = image.center.world();
                let half_w = f64::from(image.width_nm) / NM_PER_WORLD / 2.0;
                let half_h = f64::from(image.height_nm) / NM_PER_WORLD / 2.0;
                Some((x - half_w, y - half_h, x + half_w, y + half_h))
            }
        }
    }

    /// Bytes of picture data it carries.
    pub fn data_len(&self) -> usize {
        match self {
            Self::Polyline(_) => 0,
            Self::Image(image) => image.png.len(),
        }
    }
}

impl SheetArtwork {
    /// Estimated memory it takes, picture data counted as if not shared.
    pub fn size_bytes(&self) -> usize {
        let points = match &self.shape {
            ArtworkShape::Polyline(line) => line.points.len(),
            ArtworkShape::Image(_) => 0,
        };
        std::mem::size_of::<Self>()
            .saturating_add(points.saturating_mul(std::mem::size_of::<ArtPoint>()))
            .saturating_add(self.shape.data_len())
    }
}

/// The chains that draw a line of this style and width, in the units of
/// `points`. Dashes are lengthened by half the width at both ends, because
/// [`ArtLineStyle::dash_pattern`] counts on round caps and most painters end a
/// line flat. A line that would need more than `max_dashes` comes back solid.
pub fn stroke_runs(
    points: &[(f64, f64)],
    style: ArtLineStyle,
    width: f64,
    max_dashes: usize,
) -> Vec<Vec<(f64, f64)>> {
    let pattern: Vec<f64> = style.dash_pattern().iter().map(|n| n * width).collect();
    let Some(mut runs) = dash_runs(points, &pattern, max_dashes) else {
        return vec![points.to_vec()];
    };
    let push_out = |end: (f64, f64), inner: (f64, f64)| {
        let (dx, dy) = (end.0 - inner.0, end.1 - inner.1);
        let length = dx.hypot(dy);
        if length > 0.0 {
            let by = width / 2.0 / length;
            (end.0 + dx * by, end.1 + dy * by)
        } else {
            end
        }
    };
    for run in &mut runs {
        let last = run.len() - 1;
        let (start, end) = (push_out(run[0], run[1]), push_out(run[last], run[last - 1]));
        run[0] = start;
        run[last] = end;
    }
    runs
}

/// Split a chain into the drawn runs of a repeating `pattern` of drawn and
/// blank lengths, in the units of `points`. The pattern runs on through the
/// corners. `None` means draw it solid: the pattern is empty or not positive,
/// or it would need more than `max_runs` runs.
fn dash_runs(
    points: &[(f64, f64)],
    pattern: &[f64],
    max_runs: usize,
) -> Option<Vec<Vec<(f64, f64)>>> {
    let period: f64 = pattern.iter().sum();
    if pattern.len() < 2
        || !pattern.len().is_multiple_of(2)
        || !period.is_finite()
        || pattern
            .iter()
            .any(|length| *length <= 0.0 || length.is_nan())
    {
        return None;
    }
    let length: f64 = points
        .windows(2)
        .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
        .sum();
    let runs_needed = (length / period).ceil() * (pattern.len() / 2) as f64;
    if !length.is_finite() || runs_needed > max_runs as f64 {
        return None;
    }

    let mut runs = Vec::new();
    let mut run: Vec<(f64, f64)> = points.first().copied().into_iter().collect();
    let mut phase = 0;
    let mut left = pattern[0];
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let segment = (x1 - x0).hypot(y1 - y0);
        if segment <= 0.0 {
            continue;
        }
        let mut done = 0.0;
        while segment - done > left {
            done += left;
            let at = (
                x0 + (x1 - x0) * done / segment,
                y0 + (y1 - y0) * done / segment,
            );
            if phase % 2 == 0 {
                run.push(at);
                runs.push(std::mem::take(&mut run));
            } else {
                run = vec![at];
            }
            phase = (phase + 1) % pattern.len();
            left = pattern[phase];
        }
        left -= segment - done;
        if phase % 2 == 0 {
            run.push((x1, y1));
        }
    }
    if run.len() > 1 {
        runs.push(run);
    }
    Some(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn polyline(points: Vec<ArtPoint>) -> ArtworkShape {
        ArtworkShape::Polyline(ArtPolyline {
            points,
            stroke: ArtStroke::default(),
            fill: ArtFill::default(),
        })
    }

    #[test]
    fn shapes_keep_their_json_form() {
        let line = SheetArtwork {
            id: ArtworkId::new(Uuid::from_u128(1)),
            shape: ArtworkShape::Polyline(ArtPolyline {
                points: vec![ArtPoint::new(-1, 2), ArtPoint::new(75_915_300, 3)],
                stroke: ArtStroke {
                    width_nm: 500_000,
                    style: ArtLineStyle::DashDot,
                    color: Some(ArtColor {
                        r: 1,
                        g: 2,
                        b: 3,
                        alpha_ppm: 500_000,
                    }),
                },
                fill: ArtFill::Background,
            }),
        };
        let json = serde_json::to_string(&line).unwrap();
        assert_eq!(
            json,
            r#"{"id":"00000000-0000-0000-0000-000000000001","shape":{"kind":"polyline","value":{"points":[{"x_nm":-1,"y_nm":2},{"x_nm":75915300,"y_nm":3}],"stroke":{"width_nm":500000,"style":"dash_dot","color":{"r":1,"g":2,"b":3,"alpha_ppm":500000}},"fill":"background"}}}"#
        );
        assert_eq!(serde_json::from_str::<SheetArtwork>(&json).unwrap(), line);

        let image = ArtworkShape::Image(ArtImage {
            center: ArtPoint::new(4, 5),
            width_nm: 6,
            height_nm: 7,
            png: "iVBORw0KGgo=".into(),
        });
        let json = serde_json::to_string(&image).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"image","value":{"center":{"x_nm":4,"y_nm":5},"width_nm":6,"height_nm":7,"png":"iVBORw0KGgo="}}"#
        );
        assert_eq!(serde_json::from_str::<ArtworkShape>(&json).unwrap(), image);
    }

    #[test]
    fn a_bare_polyline_reads_with_the_default_look() {
        let read: ArtworkShape =
            serde_json::from_str(r#"{"kind":"polyline","value":{"points":[]}}"#).unwrap();
        assert_eq!(read, polyline(vec![]));
    }

    #[test]
    fn bounds_cover_the_line_width_and_the_picture() {
        let (x0, y0, x1, y1) = polyline(vec![
            ArtPoint::new(1_270_000, 0),
            ArtPoint::new(0, 2_540_000),
        ])
        .bounds()
        .unwrap();
        let half = 152_400.0 / NM_PER_WORLD / 2.0;
        for (got, want) in [
            (x0, -half),
            (y0, -half),
            (x1, 40.0 + half),
            (y1, 80.0 + half),
        ] {
            assert!((got - want).abs() < 1e-9, "{got} {want}");
        }
        assert_eq!(polyline(vec![ArtPoint::new(1, 1)]).bounds(), None);

        let image = |width_nm| {
            ArtworkShape::Image(ArtImage {
                center: ArtPoint::new(1_270_000, 1_270_000),
                width_nm,
                height_nm: 1_270_000,
                png: "".into(),
            })
        };
        assert_eq!(image(2_540_000).bounds(), Some((0.0, 20.0, 80.0, 60.0)));
        assert_eq!(image(0).bounds(), None);
    }

    #[test]
    fn dashes_run_on_through_a_corner() {
        let runs = dash_runs(&[(0.0, 0.0), (5.0, 0.0), (5.0, 5.0)], &[4.0, 2.0], 10).unwrap();
        assert_eq!(
            runs,
            vec![vec![(0.0, 0.0), (4.0, 0.0)], vec![(5.0, 1.0), (5.0, 5.0)]]
        );
        let corner = dash_runs(&[(0.0, 0.0), (3.0, 0.0), (3.0, 3.0)], &[4.0, 9.0], 10).unwrap();
        assert_eq!(corner, vec![vec![(0.0, 0.0), (3.0, 0.0), (3.0, 1.0)]]);
    }

    #[test]
    fn dashes_reach_as_far_as_round_caps_would() {
        let line = [(0.0, 0.0), (20.0, 0.0)];
        assert_eq!(
            stroke_runs(&line, ArtLineStyle::Dash, 1.0, 10),
            vec![
                vec![(-0.5, 0.0), (11.5, 0.0)],
                vec![(14.5, 0.0), (20.5, 0.0)]
            ]
        );
        assert_eq!(
            stroke_runs(&line, ArtLineStyle::Solid, 1.0, 10),
            vec![line.to_vec()]
        );
        assert_eq!(
            stroke_runs(&line, ArtLineStyle::Dash, 1.0, 1),
            vec![line.to_vec()]
        );
    }

    #[test]
    fn a_pattern_that_cannot_be_drawn_falls_back_to_solid() {
        let line = [(0.0, 0.0), (100.0, 0.0)];
        assert_eq!(dash_runs(&line, &[], 10), None);
        assert_eq!(dash_runs(&line, &[0.0, 0.0], 10), None);
        assert_eq!(dash_runs(&line, &[1.0], 10), None);
        assert_eq!(dash_runs(&line, &[f64::NAN, 1.0], 10), None);
        assert_eq!(dash_runs(&line, &[0.001, 0.001], 10), None);
        assert_eq!(dash_runs(&[], &[1.0, 1.0], 10), Some(vec![]));
    }
}
