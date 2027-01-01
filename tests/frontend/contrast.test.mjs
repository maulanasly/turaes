// Contrast audit: parse the design tokens straight out of the stylesheet and
// assert WCAG ratios so a palette change cannot silently regress contrast.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const css = readFileSync(new URL("../../static/css/styles.css", import.meta.url), "utf8");

function tokens(selector) {
  const block = css.match(new RegExp(`${selector}\\s*\\{([^}]*)\\}`));
  assert.ok(block, `missing token block ${selector}`);
  const out = {};
  for (const line of block[1].split(";")) {
    const m = line.match(/--([\w-]+):\s*(#[0-9a-fA-F]{6})/);
    if (m) out[m[1]] = m[2];
  }
  return out;
}

function channel(v) {
  const c = v / 255;
  return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

function luminance(hex) {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
}

function ratio(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

const THEMES = { dark: tokens(":root"), light: tokens('\\[data-theme="light"\\]') };

// Pairs that only need 3:1 (non-text UI boundaries and chart lines).
const NON_TEXT = [
  ["control-border", "bg"],
  ["control-border", "panel"],
  ["control-border", "panel-2"],
  ["signal", "panel"],
  ["signal", "bg"],
  ["signal", "panel-2"],
  ["cpu", "bg"], ["cpu", "panel"], ["cpu", "panel-2"],
  ["mem", "bg"], ["mem", "panel"], ["mem", "panel-2"],
  ["visits", "bg"], ["visits", "panel"], ["visits", "panel-2"],
];

for (const [name, t] of Object.entries(THEMES)) {
  test(`${name}: body text meets AA (4.5:1)`, () => {
    const pairs = [
      ["text", "bg"], ["text", "panel"], ["text", "panel-2"],
      ["muted", "bg"], ["muted", "panel"], ["muted", "panel-2"],
      ["accent", "bg"], ["accent", "panel"], ["accent", "panel-2"],
      ["ok", "bg"], ["ok", "panel"], ["ok", "panel-2"],
      ["warn", "bg"], ["warn", "panel"], ["warn", "panel-2"],
      ["bad", "bg"], ["bad", "panel"], ["bad", "panel-2"],
      ["signal-ink", "signal"], ["signal-ink", "bad"],
      ["bg", "warn"], ["bg", "bad"],
      ["text", "border"],
    ];
    for (const [fg, bg] of pairs) {
      const r = ratio(t[fg], t[bg]);
      assert.ok(r >= 4.5, `${name} --${fg} on --${bg} = ${r.toFixed(2)} (< 4.5)`);
    }
  });

  test(`${name}: UI boundaries and telemetry lines meet 3:1`, () => {
    for (const [fg, bg] of NON_TEXT) {
      const r = ratio(t[fg], t[bg]);
      assert.ok(r >= 3, `${name} --${fg} on --${bg} = ${r.toFixed(2)} (< 3)`);
    }
  });
}

// OKLab distance (x100), optionally through a Machado 2009 colour-blindness matrix.
const VISION = {
  normal: [[1, 0, 0], [0, 1, 0], [0, 0, 1]],
  protanopia: [[0.152286, 1.052583, -0.204868], [0.114503, 0.786281, 0.099216], [-0.003882, -0.048116, 1.051998]],
  deuteranopia: [[0.367322, 0.860646, -0.227968], [0.280085, 0.672501, 0.047413], [-0.01182, 0.04294, 0.968881]],
};

function oklab(hex, matrix) {
  const rgb = [1, 3, 5].map((i) => channel(parseInt(hex.slice(i, i + 2), 16)));
  const [r, g, b] = matrix.map((m) => Math.max(0, m[0] * rgb[0] + m[1] * rgb[1] + m[2] * rgb[2]));
  const l = Math.cbrt(0.4122 * r + 0.5363 * g + 0.0515 * b);
  const m = Math.cbrt(0.2119 * r + 0.6807 * g + 0.1074 * b);
  const s = Math.cbrt(0.0883 * r + 0.2817 * g + 0.63 * b);
  return [0.2105 * l + 0.7936 * m - 0.0041 * s, 1.978 * l - 2.4286 * m + 0.4506 * s, 0.026 * l + 0.7828 * m - 0.8087 * s];
}

function distance(a, b, matrix) {
  const [x, y] = [oklab(a, matrix), oklab(b, matrix)];
  return 100 * Math.hypot(...x.map((v, i) => v - y[i]));
}

for (const [name, t] of Object.entries(THEMES)) {
  test(`${name}: status colours stay distinguishable`, () => {
    for (const [a, b] of [["ok", "warn"], ["ok", "bad"], ["warn", "bad"]]) {
      for (const [vision, matrix] of Object.entries(VISION)) {
        // Every status also carries text, so simulated vision gets a lower bar.
        const min = vision === "normal" ? 13 : 6;
        const d = distance(t[a], t[b], matrix);
        assert.ok(d >= min, `${name} --${a} vs --${b} (${vision}) = ${d.toFixed(1)} (< ${min})`);
      }
    }
  });
}
