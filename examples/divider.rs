//! Render a voltage divider as SVG on standard output.

use std::io::{self, BufWriter, Write};

use tokito_schematic::core::{Grid, Point, Rotation, Vector};

struct Resistor {
    reference: &'static str,
    center: Point,
    resistance_kohm: u32,
    rotation: Rotation,
}

impl Resistor {
    fn place(&self, x: i64, y: i64) -> Point {
        self.center
            .checked_add(self.rotation.apply(Vector::new(x, y)))
            .expect("resistor geometry fits in schematic coordinates")
    }

    fn pins(&self) -> [Point; 2] {
        [self.place(-40, 0), self.place(40, 0)]
    }

    fn draw(&self, svg: &mut impl Write) -> io::Result<()> {
        let [first, second] = self.pins();
        let body_start = self.place(-24, 0);
        let body_end = self.place(24, 0);
        line(svg, "symbol", first, body_start)?;
        line(svg, "symbol", body_end, second)?;
        let corner_a = self.place(-24, -10);
        let corner_b = self.place(24, 10);
        let x = corner_a.x.min(corner_b.x);
        let y = corner_a.y.min(corner_b.y);
        let width = corner_a.x.abs_diff(corner_b.x);
        let height = corner_a.y.abs_diff(corner_b.y);
        let label_x = self.center.x + 28;
        let label_y = self.center.y;
        let reference = self.reference;
        let resistance = self.resistance_kohm;
        writeln!(
            svg,
            r#"<rect class="body" x="{x}" y="{y}" width="{width}" height="{height}" rx="2"/>
<text class="reference" x="{label_x}" y="{label_y}">{reference}</text>
<text class="small" x="{label_x}" y="{}">{resistance} kΩ</text>"#,
            label_y + 20,
        )
    }
}

fn line(svg: &mut impl Write, class: &str, a: Point, b: Point) -> io::Result<()> {
    assert!(a.x == b.x || a.y == b.y, "expected an orthogonal segment");
    writeln!(
        svg,
        r#"<line class="{class}" x1="{}" y1="{}" x2="{}" y2="{}"/>"#,
        a.x, a.y, b.x, b.y,
    )
}

fn terminal(svg: &mut impl Write, net: &str, at: Point, label: Point) -> io::Result<()> {
    writeln!(
        svg,
        r#"<circle class="terminal {net}" cx="{}" cy="{}" r="5"/>
<text class="net {net}" x="{}" y="{}">{net}</text>"#,
        at.x, at.y, label.x, label.y,
    )
}

fn main() -> io::Result<()> {
    let grid = Grid::new(20).expect("positive grid spacing");
    let r1 = Resistor {
        reference: "R1",
        center: grid.snap(Point::new(217, 183)),
        resistance_kohm: 10,
        rotation: Rotation::R90,
    };
    let r2 = Resistor {
        reference: "R2",
        center: grid.snap(Point::new(222, 341)),
        resistance_kohm: 10,
        rotation: Rotation::R90,
    };
    let [r1_top, r1_bottom] = r1.pins();
    let [r2_top, r2_bottom] = r2.pins();
    let vin = Point::new(r1_top.x, 120);
    let tap = Point::new(r1_bottom.x, 260);
    let vout = Point::new(380, tap.y);
    let gnd = Point::new(r2_bottom.x, 420);

    let mut svg = BufWriter::new(io::stdout().lock());
    writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="760" height="480" viewBox="0 0 760 480" role="img" aria-labelledby="title description">
<title id="title">Two-resistor voltage divider</title>
<desc id="description">VIN connects to R1. A junction between R1 and R2 feeds VOUT. R2 returns to ground. Both resistors are 10 kiloohms, so the unloaded output is half the input voltage relative to ground.</desc>
<style>
svg {{
  --paper: #faf9f5; --ink: #212925; --muted: #515b54; --border: #c5cdc5;
  --dot: #d4dcd4; --panel: #eef2ec; --in: #1b6248; --out: #854000; --gnd: #465982;
  font-family: system-ui, sans-serif;
}}
@media (prefers-color-scheme: dark) {{
  svg {{
    --paper: #171e1c; --ink: #eef4ee; --muted: #bac7be; --border: #48584f;
    --dot: #394a42; --panel: #212d27; --in: #8ee3b8; --out: #ffc27a; --gnd: #b1c9ff;
  }}
}}
text {{ fill: var(--ink); }}
.heading {{ font-size: 28px; font-weight: 700; }}
.reference, .note {{ font-size: 16px; font-weight: 700; }}
.small {{ font-size: 14px; fill: var(--muted); }}
.net {{ font: bold 15px ui-monospace, monospace; fill: var(--net); }}
.VIN {{ --net: var(--in); }}
.VOUT {{ --net: var(--out); }}
.GND {{ --net: var(--gnd); }}
.wire, .symbol, .body, .terminal {{ stroke-width: 2.5; }}
.wire {{ stroke: var(--net); stroke-linecap: round; }}
.symbol, .body {{ stroke: var(--ink); }}
.body, .terminal {{ fill: var(--paper); }}
.terminal {{ stroke: var(--net); }}
</style>
<defs><pattern id="grid" x="-2" y="-2" width="{spacing}" height="{spacing}" patternUnits="userSpaceOnUse">
<circle cx="2" cy="2" r="1.15" fill="var(--dot)"/>
</pattern></defs>
<rect x="1" y="1" width="758" height="478" rx="18" fill="var(--paper)" stroke="var(--border)"/>
<text x="28" y="48" class="heading">Two-resistor voltage divider</text>
<path d="M28 66 H732" stroke="var(--border)"/>
<rect x="28" y="84" width="414" height="368" rx="12" fill="url(#grid)" stroke="var(--border)"/>
<rect x="458" y="84" width="274" height="368" rx="12" fill="var(--panel)"/>
<text x="482" y="127" class="note">Symbol placement</text>
<text x="482" y="152" class="small">Centers snap to a {spacing}-unit grid.</text>
<text x="482" y="174" class="small">A {rotation}° turn places pins vertically.</text>
<path d="M482 194 H708" stroke="var(--border)"/>
<text x="482" y="230" class="note">Output junction</text>
<text x="482" y="255" class="small">R1, R2 and VOUT meet at</text>
<text x="482" y="277" class="small">sheet point ({tap_x}, {tap_y}).</text>
<path d="M482 298 H708" stroke="var(--border)"/>
<text x="482" y="335" class="note">Unloaded output</text>
<text x="482" y="364" class="small">VOUT = VIN × R2 / (R1 + R2)</text>
<text x="482" y="403" class="heading">½ VIN</text>"#,
        spacing = grid.spacing(),
        rotation = r1.rotation.degrees(),
        tap_x = tap.x,
        tap_y = tap.y,
    )?;

    line(&mut svg, "wire VIN", vin, r1_top)?;
    line(&mut svg, "wire VOUT", r1_bottom, tap)?;
    line(&mut svg, "wire VOUT", tap, r2_top)?;
    line(&mut svg, "wire VOUT", tap, vout)?;
    line(&mut svg, "wire GND", r2_bottom, gnd)?;
    r1.draw(&mut svg)?;
    r2.draw(&mut svg)?;
    writeln!(
        svg,
        r#"<circle class="VOUT" cx="{}" cy="{}" r="5" fill="var(--net)"/>"#,
        tap.x, tap.y,
    )?;
    terminal(&mut svg, "VIN", vin, Point::new(vin.x - 51, vin.y + 5))?;
    terminal(&mut svg, "VOUT", vout, Point::new(vout.x - 16, vout.y - 14))?;
    terminal(&mut svg, "GND", gnd, Point::new(gnd.x - 51, gnd.y + 5))?;
    writeln!(svg, "</svg>")?;
    svg.flush()
}
