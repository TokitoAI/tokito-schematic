#!/usr/bin/env bash
# Render an accessible SVG benchmark chart from JSONL samples produced by
# scripts/benchmark.sh. Requires Bash, jq, and awk (no Python dependency).
#
# Usage:
#   scripts/benchmark-chart.sh docs/scale-samples.jsonl > docs/images/benchmarks.svg
#   scripts/benchmark-chart.sh < docs/scale-samples.jsonl > docs/images/benchmarks.svg
set -euo pipefail
export LC_ALL=C

if (( $# > 1 )); then
    echo "usage: $0 [samples.jsonl]" >&2
    exit 2
fi

for cmd in jq awk; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "error: required tool '$cmd' not found in PATH" >&2
        exit 1
    fi
done

input=${1:--}
if [[ $input != "-" && ! -r $input ]]; then
    echo "error: cannot read samples file: $input" >&2
    exit 1
fi

jq_filter='
  def median:
    sort
    | length as $n
    | if ($n % 2) == 1 then .[($n - 1) / 2]
      else (.[($n / 2) - 1] + .[$n / 2]) / 2
      end;

  if length == 0 then
    error("No benchmark samples found")
  else . end
  | group_by(.symbols)
  | sort_by(.[0].symbols)
  | (.[0] | length) as $reps
  | if any(.[]; length != $reps) then
      error("Every schematic size must have the same number of repetitions")
    elif any(.[][];
      (.layout_clear != true)
      or (.sheets | type != "number" or . <= 0)
      or (.symbols | type != "number" or . <= 0)
      or (.routed_nets != .symbols)
      or ((.wire_edges | type != "number") or .wire_edges < .routed_nets)
      or ((.resolved_nets | type != "number") or .resolved_nets <= .routed_nets)
      or ([.layout_wall_ns, .route_wall_ns, .connectivity_wall_ns, .total_wall_ns, .peak_rss_kib]
          | any(type != "number" or . <= 0))
      or (.total_cpu_ns | type != "number" or . < 0)
    ) then
      error("Invalid or unverified benchmark sample detected")
    else . end
  | .[]
  | [
      $reps,
      .[0].sheets,
      .[0].symbols,
      .[0].routed_nets,
      (map(.wire_edges) | median),
      ((map(.layout_wall_ns) | median) / 1e6),
      ((map(.route_wall_ns) | median) / 1e6),
      ((map(.connectivity_wall_ns) | median) / 1e6),
      ((map(.total_wall_ns) | median) / 1e6),
      ((map(.total_wall_ns) | min) / 1e6),
      ((map(.total_wall_ns) | max) / 1e6),
      ((map(.total_cpu_ns) | median) / 1e6),
      ((map(.peak_rss_kib) | median) / 1024),
      (.[0].cpu_source // "proc_schedstat")
    ]
  | @tsv
'

run_jq() {
    if [[ $input == "-" ]]; then
        jq -sr "$jq_filter"
    else
        jq -sr "$jq_filter" "$input"
    fi
}

run_jq | awk -F '\t' '
function comma_int(v,    s, out, n, i) {
    s = sprintf("%.0f", v)
    n = length(s)
    out = ""
    for (i = 1; i <= n; i++) {
        out = out substr(s, i, 1)
        if (i < n && (n - i) % 3 == 0) out = out ","
    }
    return out
}

function fmt_ms(v) {
    if (v >= 100.0) return sprintf("%.1f", v)
    if (v >= 10.0)  return sprintf("%.2f", v)
    return sprintf("%.2f", v)
}

function nice_ceil(v,    exp10, scaled, mult) {
    if (v <= 0) return 1
    exp10 = 1
    while (v / exp10 >= 10) exp10 *= 10
    while (v / exp10 < 1)   exp10 /= 10
    scaled = v / exp10
    if (scaled <= 1.0)      mult = 1.0
    else if (scaled <= 1.2) mult = 1.2
    else if (scaled <= 1.5) mult = 1.5
    else if (scaled <= 2.0) mult = 2.0
    else if (scaled <= 2.5) mult = 2.5
    else if (scaled <= 3.0) mult = 3.0
    else if (scaled <= 4.0) mult = 4.0
    else if (scaled <= 5.0) mult = 5.0
    else if (scaled <= 6.0) mult = 6.0
    else if (scaled <= 8.0) mult = 8.0
    else                    mult = 10.0
    return mult * exp10
}

function bar_w(val, maxv, span,    w) {
    if (maxv <= 0 || val <= 0) return 0
    w = span * val / maxv
    if (w > span) w = span
    if (w < 1.5)  w = 1.5
    return w
}

{
    n++
    reps = $1 + 0
    sheets[n]   = $2 + 0
    symbols[n]  = $3 + 0
    routed[n]   = $4 + 0
    edges[n]    = $5 + 0
    lay_ms[n]   = $6 + 0
    rte_ms[n]   = $7 + 0
    con_ms[n]   = $8 + 0
    tot_ms[n]   = $9 + 0
    min_ms[n]   = $10 + 0
    max_ms[n]   = $11 + 0
    cpu_ms[n]   = $12 + 0
    rss_mib[n]  = $13 + 0
    cpu_src     = $14

    stack_sum = lay_ms[n] + rte_ms[n] + con_ms[n]
    if (stack_sum > max_time)  max_time = stack_sum
    if (max_ms[n] > max_time)  max_time = max_ms[n]
    if (cpu_ms[n] > max_time)  max_time = cpu_ms[n]
    if (rss_mib[n] > max_rss)  max_rss  = rss_mib[n]
}

END {
    if (n < 1) {
        print "error: no rows to plot" > "/dev/stderr"
        exit 1
    }

    time_axis = nice_ceil(max_time * 1.06)
    rss_axis  = nice_ceil(max_rss * 1.08)

    width = 960
    row_h = 84
    header_h = 92
    footer_h = 74
    height = header_h + n * row_h + footer_h

    # Left panel: Wall & CPU time (ms)
    lp_x = 24
    lp_w = 576
    lp_bar_x = 168
    lp_bar_w = 308
    lp_val_x = lp_x + lp_w - 18

    # Right panel: Peak RSS (MiB)
    rp_x = 616
    rp_w = 320
    rp_bar_x = rp_x + 18
    rp_bar_w = 198
    rp_val_x = rp_x + rp_w - 18

    # Colorblind-safe high-contrast palette on dark slate (#0f172a)
    bg_page    = "#0f172a"
    bg_panel   = "#131f33"
    stroke_box = "#24344d"
    track_col  = "#1e293b"
    grid_col   = "#253449"
    fg_primary = "#f8fafc"
    fg_muted   = "#cbd5e1"
    fg_subtle  = "#94a3b8"

    c_layout = "#56b4e9"   # sky blue (Okabe-Ito)
    c_route  = "#2dd4bf"   # high-contrast teal
    c_conn   = "#fbbf24"   # warm amber
    c_cpu    = "#f472b6"   # magenta-pink
    c_rss    = "#a78bfa"   # soft violet
    c_whisk  = "#e2e8f0"   # min-max whisker

    # Build accessible <desc> with exact medians for screen readers
    desc = sprintf("Median of %d fresh-process runs per schematic size. ", reps)
    for (i = 1; i <= n; i++) {
        desc = desc sprintf("%s symbols (%d %s): total wall %s ms (layout %s ms, route %s ms, connectivity %s ms), CPU %s ms, peak RSS %.1f MiB. ",
            comma_int(symbols[i]), sheets[i], (sheets[i] == 1 ? "sheet" : "sheets"),
            fmt_ms(tot_ms[i]), fmt_ms(lay_ms[i]), fmt_ms(rte_ms[i]), fmt_ms(con_ms[i]),
            fmt_ms(cpu_ms[i]), rss_mib[i])
    }

    printf "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 %d %d\" width=\"%d\" height=\"%d\" role=\"img\" aria-labelledby=\"chart-title chart-desc\">\n", width, height, width, height
    print "  <title id=\"chart-title\">tokito-schematic Scale Benchmark Performance</title>"
    printf "  <desc id=\"chart-desc\">%s</desc>\n", desc
    print "  <style>"
    print "    .font { font-family: system-ui, -apple-system, \"Segoe UI\", Roboto, Helvetica, Arial, sans-serif; }"
    print "    .mono { font-family: ui-monospace, \"SFMono-Regular\", Menlo, Consolas, monospace; font-variant-numeric: tabular-nums; }"
    print "  </style>"

    # Card background
    printf "  <rect x=\"0.5\" y=\"0.5\" width=\"%d\" height=\"%d\" rx=\"14\" fill=\"%s\" stroke=\"%s\"/>\n", width - 1, height - 1, bg_page, stroke_box

    # Header
    printf "  <text x=\"28\" y=\"36\" class=\"font\" font-size=\"20\" font-weight=\"700\" fill=\"%s\">tokito-schematic — Reproducible Scale Benchmark</text>\n", fg_primary
    printf "  <text x=\"28\" y=\"57\" class=\"font\" font-size=\"12.5\" fill=\"%s\">Median of %d fresh Linux processes per size · Placement (Sugiyama) + Core A* Routing + Connectivity &amp; V2 Export</text>\n", fg_muted, reps

    # Panel frames
    panel_y = 74
    panel_h = n * row_h + 26
    printf "  <rect x=\"%d\" y=\"%d\" width=\"%d\" height=\"%d\" rx=\"10\" fill=\"%s\" stroke=\"%s\"/>\n", lp_x, panel_y, lp_w, panel_h, bg_panel, stroke_box
    printf "  <rect x=\"%d\" y=\"%d\" width=\"%d\" height=\"%d\" rx=\"10\" fill=\"%s\" stroke=\"%s\"/>\n", rp_x, panel_y, rp_w, panel_h, bg_panel, stroke_box

    # Panel titles
    printf "  <text x=\"%d\" y=\"%d\" class=\"font\" font-size=\"13.5\" font-weight=\"700\" fill=\"%s\">Wall Time by Phase vs. CPU Time (ms)</text>\n", lp_x + 16, panel_y + 22, fg_primary
    printf "  <text x=\"%d\" y=\"%d\" class=\"font\" font-size=\"13.5\" font-weight=\"700\" fill=\"%s\">Peak RSS Memory (MiB)</text>\n", rp_x + 16, panel_y + 22, fg_primary

    # Vertical 0-based linear reference gridlines (0%, 25%, 50%, 75%, 100%)
    grid_top = panel_y + 32
    grid_bot = panel_y + panel_h - 14
    for (t = 0; t <= 4; t++) {
        gx = lp_bar_x + lp_bar_w * t / 4.0
        tv = time_axis * t / 4.0
        printf "  <line x1=\"%.1f\" y1=\"%d\" x2=\"%.1f\" y2=\"%d\" stroke=\"%s\" stroke-dasharray=\"%s\"/>\n", gx, grid_top, gx, grid_bot, grid_col, (t == 0 ? "none" : "2,3")
        printf "  <text x=\"%.1f\" y=\"%d\" text-anchor=\"middle\" class=\"mono\" font-size=\"10\" fill=\"%s\">%s</text>\n", gx, grid_bot + 11, fg_subtle, (t == 0 ? "0" : fmt_ms(tv))

        rx = rp_bar_x + rp_bar_w * t / 4.0
        rv = rss_axis * t / 4.0
        printf "  <line x1=\"%.1f\" y1=\"%d\" x2=\"%.1f\" y2=\"%d\" stroke=\"%s\" stroke-dasharray=\"%s\"/>\n", rx, grid_top, rx, grid_bot, grid_col, (t == 0 ? "none" : "2,3")
        printf "  <text x=\"%.1f\" y=\"%d\" text-anchor=\"middle\" class=\"mono\" font-size=\"10\" fill=\"%s\">%s</text>\n", rx, grid_bot + 11, fg_subtle, (t == 0 ? "0" : sprintf("%.0f", rv))
    }

    # Data rows
    for (i = 1; i <= n; i++) {
        ry = header_h + 14 + (i - 1) * row_h
        sh_unit = (sheets[i] == 1 ? "sheet" : "sheets")

        # Left label: symbol count + sheet count
        printf "  <text x=\"%d\" y=\"%d\" class=\"font\" font-size=\"14\" font-weight=\"700\" fill=\"%s\">%s symbols</text>\n", lp_x + 16, ry + 18, fg_primary, comma_int(symbols[i])
        printf "  <text x=\"%d\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">%d %s · %s nets</text>\n", lp_x + 16, ry + 35, fg_subtle, sheets[i], sh_unit, comma_int(routed[i])

        # Stacked wall-time track & segments
        wall_y = ry + 6
        wall_h = 16
        printf "  <rect x=\"%d\" y=\"%d\" width=\"%d\" height=\"%d\" rx=\"3\" fill=\"%s\"/>\n", lp_bar_x, wall_y, lp_bar_w, wall_h, track_col

        w_lay = lp_bar_w * lay_ms[i] / time_axis
        w_rte = lp_bar_w * rte_ms[i] / time_axis
        w_con = lp_bar_w * con_ms[i] / time_axis
        if (w_lay + w_rte + w_con > lp_bar_w) {
            scale_f = lp_bar_w / (w_lay + w_rte + w_con)
            w_lay *= scale_f; w_rte *= scale_f; w_con *= scale_f
        }
        x0 = lp_bar_x
        if (w_lay > 0) {
            printf "  <rect x=\"%.2f\" y=\"%d\" width=\"%.2f\" height=\"%d\" rx=\"2\" fill=\"%s\"/>\n", x0, wall_y, (w_lay < 1.2 ? 1.2 : w_lay), wall_h, c_layout
            x0 += w_lay
        }
        if (w_rte > 0) {
            printf "  <rect x=\"%.2f\" y=\"%d\" width=\"%.2f\" height=\"%d\" fill=\"%s\"/>\n", x0, wall_y, (w_rte < 1.2 ? 1.2 : w_rte), wall_h, c_route
            x0 += w_rte
        }
        if (w_con > 0) {
            printf "  <rect x=\"%.2f\" y=\"%d\" width=\"%.2f\" height=\"%d\" rx=\"2\" fill=\"%s\"/>\n", x0, wall_y, (w_con < 1.2 ? 1.2 : w_con), wall_h, c_conn
        }

        # Min-max whisker across fresh repetitions (when reps > 1)
        if (reps > 1) {
            wx1 = lp_bar_x + lp_bar_w * min_ms[i] / time_axis
            wx2 = lp_bar_x + lp_bar_w * max_ms[i] / time_axis
            if (wx2 > lp_bar_x + lp_bar_w) wx2 = lp_bar_x + lp_bar_w
            wmid = wall_y + wall_h / 2.0
            printf "  <line x1=\"%.2f\" y1=\"%.1f\" x2=\"%.2f\" y2=\"%.1f\" stroke=\"%s\" stroke-width=\"1.4\"/>\n", wx1, wmid, wx2, wmid, c_whisk
            printf "  <line x1=\"%.2f\" y1=\"%.1f\" x2=\"%.2f\" y2=\"%.1f\" stroke=\"%s\" stroke-width=\"1.4\"/>\n", wx1, wall_y + 3, wx1, wall_y + wall_h - 3, c_whisk
            printf "  <line x1=\"%.2f\" y1=\"%.1f\" x2=\"%.2f\" y2=\"%.1f\" stroke=\"%s\" stroke-width=\"1.4\"/>\n", wx2, wall_y + 3, wx2, wall_y + wall_h - 3, c_whisk
        }

        # Paired CPU-time bar directly beneath wall-time bar
        cpu_y = wall_y + wall_h + 6
        cpu_h = 9
        printf "  <rect x=\"%d\" y=\"%d\" width=\"%d\" height=\"%d\" rx=\"2\" fill=\"%s\"/>\n", lp_bar_x, cpu_y, lp_bar_w, cpu_h, track_col
        w_cpu = bar_w(cpu_ms[i], time_axis, lp_bar_w)
        if (w_cpu > 0) {
            printf "  <rect x=\"%d\" y=\"%d\" width=\"%.2f\" height=\"%d\" rx=\"2\" fill=\"%s\"/>\n", lp_bar_x, cpu_y, w_cpu, cpu_h, c_cpu
        }

        # Numeric readouts (right-aligned, tabular)
        printf "  <text x=\"%d\" y=\"%d\" text-anchor=\"end\" class=\"mono\" font-size=\"13.5\" font-weight=\"700\" fill=\"%s\">%s ms</text>\n", lp_val_x, wall_y + 13, fg_primary, fmt_ms(tot_ms[i])
        printf "  <text x=\"%d\" y=\"%d\" text-anchor=\"end\" class=\"mono\" font-size=\"11\" fill=\"%s\">CPU %s ms</text>\n", lp_val_x, cpu_y + 9, c_cpu, fmt_ms(cpu_ms[i])

        # Phase split caption under CPU bar
        printf "  <text x=\"%d\" y=\"%d\" class=\"mono\" font-size=\"10.5\" fill=\"%s\">L %s · R %s · C %s ms</text>\n", lp_bar_x, cpu_y + 24, fg_subtle, fmt_ms(lay_ms[i]), fmt_ms(rte_ms[i]), fmt_ms(con_ms[i])

        # Right panel: Peak RSS bar + verified edge count
        rss_y = wall_y + 3
        rss_h = 16
        printf "  <rect x=\"%d\" y=\"%d\" width=\"%d\" height=\"%d\" rx=\"3\" fill=\"%s\"/>\n", rp_bar_x, rss_y, rp_bar_w, rss_h, track_col
        w_rss = bar_w(rss_mib[i], rss_axis, rp_bar_w)
        printf "  <rect x=\"%d\" y=\"%d\" width=\"%.2f\" height=\"%d\" rx=\"3\" fill=\"%s\"/>\n", rp_bar_x, rss_y, w_rss, rss_h, c_rss
        printf "  <text x=\"%d\" y=\"%d\" text-anchor=\"end\" class=\"mono\" font-size=\"13.5\" font-weight=\"700\" fill=\"%s\">%.1f MiB</text>\n", rp_val_x, rss_y + 13, fg_primary, rss_mib[i]
        printf "  <text x=\"%d\" y=\"%d\" class=\"mono\" font-size=\"10.5\" fill=\"%s\">%s wire edges verified</text>\n", rp_bar_x, rss_y + 32, fg_subtle, comma_int(edges[i])
    }

    # Legend + footer
    leg_y = height - 42
    printf "  <rect x=\"28\" y=\"%d\" width=\"11\" height=\"11\" rx=\"2\" fill=\"%s\"/>\n", leg_y - 9, c_layout
    printf "  <text x=\"44\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Placement (L)</text>\n", leg_y, fg_muted

    printf "  <rect x=\"148\" y=\"%d\" width=\"11\" height=\"11\" rx=\"2\" fill=\"%s\"/>\n", leg_y - 9, c_route
    printf "  <text x=\"164\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Core A* Route (R)</text>\n", leg_y, fg_muted

    printf "  <rect x=\"292\" y=\"%d\" width=\"11\" height=\"11\" rx=\"2\" fill=\"%s\"/>\n", leg_y - 9, c_conn
    printf "  <text x=\"308\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Connectivity &amp; V2 (C)</text>\n", leg_y, fg_muted

    printf "  <rect x=\"456\" y=\"%d\" width=\"11\" height=\"11\" rx=\"2\" fill=\"%s\"/>\n", leg_y - 9, c_cpu
    printf "  <text x=\"472\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Total CPU</text>\n", leg_y, fg_muted

    if (reps > 1) {
        printf "  <line x1=\"554\" y1=\"%d\" x2=\"570\" y2=\"%d\" stroke=\"%s\" stroke-width=\"1.6\"/>\n", leg_y - 4, leg_y - 4, c_whisk
        printf "  <line x1=\"554\" y1=\"%d\" x2=\"554\" y2=\"%d\" stroke=\"%s\" stroke-width=\"1.6\"/>\n", leg_y - 8, leg_y, c_whisk
        printf "  <line x1=\"570\" y1=\"%d\" x2=\"570\" y2=\"%d\" stroke=\"%s\" stroke-width=\"1.6\"/>\n", leg_y - 8, leg_y, c_whisk
        printf "  <text x=\"576\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Wall min–max</text>\n", leg_y, fg_muted
    }

    printf "  <rect x=\"682\" y=\"%d\" width=\"11\" height=\"11\" rx=\"2\" fill=\"%s\"/>\n", leg_y - 9, c_rss
    printf "  <text x=\"698\" y=\"%d\" class=\"font\" font-size=\"11.5\" fill=\"%s\">Peak RSS (VmHWM)</text>\n", leg_y, fg_muted

    printf "  <text x=\"28\" y=\"%d\" class=\"font\" font-size=\"10.5\" fill=\"%s\">Wall: std::time::Instant · CPU: Linux %s · Peak RSS: /proc/self/status VmHWM · Linear 0-based axes</text>\n", height - 16, fg_subtle, cpu_src
    print "</svg>"
}
'
