/**
 * bayou at night: a moon rising behind a line of bald cypress, mist lying on
 * black water, Spanish moss hanging from the trees, and fireflies blinking
 * low over the water.
 *
 * Built once per grid size: the sky, the tree silhouettes (each a buttressed
 * trunk under a flat, ragged crown), and the moss strands. Per frame: mist
 * drifts, the moss sways, the water mirrors everything above the horizon
 * through moving ripples, the moon's path glitters, stars twinkle, and the
 * fireflies wander and flash with their reflections under them.
 */
import {
  createHalftone,
  DOTS,
  fbm,
  hash,
  mix,
  noise,
  type Scene,
  smooth,
} from "@/lib/ascii/kit";

const PALETTE = [
  // night air and black water
  "#0d1716",
  "#111e1c",
  "#162623",
  // the moonlit haze, one teal from deep to pale, so a gradient in it
  // steps smoothly instead of jumping between hues
  "#1d302c",
  "#26403a",
  "#30514a",
  "#3c645b",
  "#4a786d",
  "#598c80",
  "#69a193",
  "#79b5a6",
  "#8bc8b9",
  "#a5d9cb",
  "#c3e8de",
  "#e2f4ee",
  // the moon
  "#f7f5e6",
  "#fbf0c9",
  "#e9dba6",
  // firefly light: the brand teals, and a yellow-green
  "#1b997f",
  "#2fd4b0",
  "#65e3c5",
  "#a3efdb",
  "#c9f08a",
  "#9fdc7a",
] as const;

const SKY = 0;
const FAR = 1;
const MID = 2;
const NEAR = 3;
const WATER = 4;

interface Cypress {
  x: number; // trunk axis
  base: number; // row the trunk meets the water
  height: number;
  seed: number;
  spread?: number; // crown width, relative to the usual
}

interface Strand {
  x: number;
  top: number;
  length: number;
  phase: number;
}

/**
 * Where things sit, as shares of the width and height. A phone held upright
 * gets a higher horizon, the moon nearer the middle, and a lower glow so the
 * copy over the sky stays on dark.
 */
function framing(W: number, H: number) {
  return W < H * 1.15
    ? { horizon: 0.85, moon: { x: 0.7, y: 0.72, r: 4.2 }, glowHeight: 30 }
    : { horizon: 0.77, moon: { x: 0.79, y: 0.57, r: 5.6 }, glowHeight: 44 };
}

/** The hero: framed by old trees, the moon low on the right. */
export const night: Scene = {
  glyphs: DOTS,
  palette: PALETTE,
  still: 6.5,
  build: paint,
};

function paint(W: number, H: number) {
  const { horizon, moon, glowHeight } = framing(W, H);
  const N = W * H;
  const halftone = createHalftone(PALETTE);
  const U = H / 100; // the unit every size scales by
  const HZ = Math.round(H * horizon);
  const MX = W * moon.x;
  const MY = H * moon.y;
  const MR = Math.max(2.2, moon.r * U);
  // how wide the moonlight spreads along the horizon
  const reach = 42 * U;

  const layer = new Uint8Array(N).fill(SKY);
  const sr = new Float32Array(N);
  const sg = new Float32Array(N);
  const sb = new Float32Array(N);
  const mistAmt = new Float32Array(N); // drifting mist in front of a cell
  const lift = new Float32Array(N); // the dither floor

  // --- cypress silhouettes -------------------------------------------------
  // A bald cypress: a straight trunk that flares into buttresses at the water,
  // under one flat-topped crown with a ragged underside that moss hangs from,
  // and on older trees a lower pad or two out on a bare limb.
  const strands: Strand[] = [];
  const paintCypress = (tree: Cypress, target: number, moss: boolean) => {
    const { x: tx, base, height: h, seed, spread = 1 } = tree;
    const set = (x: number, r: number) => {
      if (x < 0 || x >= W || r < 0 || r >= H) return;
      const k = r * W + x;
      if (layer[k] < target) layer[k] = target;
    };
    const hang = (x: number, top: number, length: number) => {
      if (moss && length >= 1) {
        strands.push({
          x,
          top,
          length,
          phase: hash(x, seed + 9) * Math.PI * 2,
        });
      }
    };
    const top = base - h;
    const depth = h * (0.22 + 0.1 * hash(seed, 3));
    const half = h * (0.26 + 0.16 * hash(seed, 4)) * spread;
    const lean = (hash(seed, 1) - 0.5) * 0.12;
    const axis = (r: number) => tx + lean * (base - r);
    const crownX = axis(top);

    // trunk: thin up in the crown, flaring into buttresses at the waterline
    for (let r = Math.floor(top + depth * 0.5); r <= Math.ceil(base); r++) {
      const up = base - r;
      const w = h * 0.018 + h * 0.09 * Math.exp(-up / (h * 0.09)) + 0.45;
      const fluted = w * (0.85 + 0.3 * noise(r * 0.5, seed));
      const cx = axis(r);
      for (let x = Math.floor(cx - fluted); x <= Math.ceil(cx + fluted); x++) {
        if (Math.abs(x + 0.5 - cx) <= fluted) set(x, r);
      }
    }

    // the crown, column by column: a near-flat top that drops away at the
    // sides, an underside that hangs deepest in the middle, frayed all round,
    // with a few holes where the sky shows through
    for (
      let x = Math.floor(crownX - half * 1.2);
      x <= Math.ceil(crownX + half * 1.2);
      x++
    ) {
      const u = (x + 0.5 - crownX) / half;
      if (Math.abs(u) > 1.15) continue;
      const bumps = fbm(x * 0.22, seed * 0.37, 2);
      const colTop = top + depth * (0.3 * u * u * u * u + 0.35 * (1 - bumps));
      const sag = Math.sqrt(Math.max(0, 1 - u * u * 0.85));
      const colBottom =
        top +
        depth * (0.45 + 0.55 * sag) * (0.82 + 0.36 * noise(x * 0.45, seed + 2));
      for (let r = Math.floor(colTop); r <= Math.ceil(colBottom); r++) {
        if (noise(x * 0.42 + seed, r * 0.7) > 0.8) continue;
        set(x, r);
      }
      // moss hangs in curtains: long where a noise field says so, short elsewhere
      if (hash(x, seed + 3) < 0.62) {
        const curtain = smooth(0.35, 0.7, noise(x * 0.18, seed + 4));
        hang(
          x,
          colBottom,
          h *
            (0.04 + (0.1 + 0.22 * curtain) * hash(x, seed + 5)) *
            (1 - 0.4 * Math.abs(u)),
        );
      }
    }

    // older trees hold a lower pad out on a bare limb
    const pads = hash(seed, 6) > 0.45 ? 1 + Math.floor(hash(seed, 7) * 2) : 0;
    for (let i = 0; i < pads; i++) {
      const sideward = (i % 2 ? -1 : 1) * (hash(seed, 8) > 0.5 ? 1 : -1);
      const py = top + depth + h * (0.06 + 0.12 * hash(seed, 20 + i));
      const px =
        axis(py) + sideward * half * (0.75 + 0.35 * hash(seed, 30 + i));
      const rx = half * (0.35 + 0.2 * hash(seed, 40 + i));
      const ry = Math.max(1, h * 0.04);
      // the limb, rising from the trunk to the pad
      const fromY = py + h * 0.1;
      const steps =
        Math.ceil(Math.abs(px - axis(fromY)) + Math.abs(py - fromY)) + 1;
      for (let s = 0; s <= steps; s++) {
        const k = s / steps;
        set(Math.round(mix(axis(fromY), px, k)), Math.round(mix(fromY, py, k)));
      }
      for (
        let x = Math.floor(px - rx * 1.2);
        x <= Math.ceil(px + rx * 1.2);
        x++
      ) {
        const u = (x + 0.5 - px) / rx;
        const thick = ry * (1 - u * u) * (0.8 + 0.5 * noise(x * 0.5, seed + i));
        if (thick <= 0) continue;
        for (
          let r = Math.floor(py - thick);
          r <= Math.ceil(py + thick * 0.6);
          r++
        )
          set(x, r);
        if (hash(x, seed + 11 + i) < 0.45)
          hang(x, py + thick * 0.6, h * (0.03 + 0.12 * hash(x, seed + 13)));
      }
    }
  };

  // far treeline: low and hazy, a ragged band of small crowns
  for (let x = 0; x < W; x++) {
    const top = HZ - U * (1.4 + 3 * fbm((x * 0.05) / U, 3.7, 3));
    for (let r = Math.max(0, Math.floor(top)); r < HZ; r++)
      layer[r * W + x] = FAR;
  }
  for (let x = hash(1, 1) * 6 * U; x < W; x += U * (4 + hash(x | 0, 2) * 7)) {
    paintCypress(
      { x, base: HZ + 0.5, height: U * (5 + hash(x | 0, 3) * 7), seed: x | 0 },
      FAR,
      false,
    );
  }
  // the middle distance: a close-set line of cypress standing in the water,
  // their crowns running together, with taller old trees standing out of it.
  // The line thins under the moon, so its light reaches the water.
  const midTrees: Cypress[] = [];
  for (let x = hash(2, 2) * U * 6; x < W; x += U * (6 + hash(x | 0, 4) * 9)) {
    const open = smooth(MR * 1.2, MR * 3.5, Math.abs(x - MX));
    if (hash(x | 0, 7) > 0.25 + 0.75 * open) continue;
    const height = U * (8 + hash(x | 0, 5) * 11) * (0.55 + 0.45 * open);
    midTrees.push({
      x,
      base: HZ + 0.5 + U * hash(x | 0, 6),
      height,
      seed: 100 + (x | 0),
    });
  }
  for (
    let x = hash(3, 3) * U * 30;
    x < W;
    x += U * (34 + hash(x | 0, 8) * 30)
  ) {
    if (Math.abs(x - MX) < MR * 2.5) continue;
    const height = U * (20 + hash(x | 0, 9) * 14);
    midTrees.push({
      x,
      base: HZ + 0.5 + U * hash(x | 0, 10) * 1.5,
      height,
      seed: 200 + (x | 0),
    });
  }
  // one old tree just off the moon, its crown and moss crossing the disc
  midTrees.push({
    x: MX - MR * 1.4 - 6 * U,
    base: HZ + 0.8,
    height: HZ - MY + MR * 1.3,
    seed: 311,
  });
  for (const tree of midTrees) paintCypress(tree, MID, true);
  // two old trees frame the view, cut by the edges, crowns out of frame
  const portrait = W < H;
  const narrow = Math.min(1, (W * 0.16) / H);
  paintCypress(
    {
      x: portrait ? -W * 0.08 : W * 0.02,
      base: H * 0.97,
      height: H * 1.25,
      seed: 501,
      spread: narrow,
    },
    NEAR,
    false,
  );
  paintCypress(
    {
      x: portrait ? W * 1.08 : W * 1.01,
      base: H * 0.9,
      height: H * 1.1,
      seed: 733,
      spread: narrow * 0.8,
    },
    NEAR,
    false,
  );

  // rims: the edge of a silhouette facing the moon catches its light
  const rim = new Float32Array(N);
  for (let r = 1; r < H - 1; r++) {
    for (let x = 1; x < W - 1; x++) {
      const k = r * W + x;
      if (layer[k] < MID) continue;
      const toward = x < MX ? 1 : -1;
      const open = (dx: number, dr: number) =>
        layer[(r + dr) * W + x + dx] < layer[k];
      rim[k] =
        open(toward, 0) || open(0, -1) ? 1 : open(toward * 2, 0) ? 0.45 : 0;
    }
  }

  // --- static colour of everything above the water -------------------------
  for (let r = 0; r < HZ; r++) {
    const y = r + 0.5;
    for (let x = 0; x < W; x++) {
      const k = r * W + x;
      const dx = x + 0.5 - MX;
      const dy = y - MY;
      const d = Math.sqrt(dx * dx + dy * dy);
      // sky: near black overhead; low down a band of moonlit haze rises from
      // the horizon to just above the tallest crowns, brightest under the moon
      // and falling away into the dark toward the far side
      const low = smooth(HZ - glowHeight * U, HZ - U, y) ** 1.4;
      const veil = 0.88 + 0.24 * fbm(x * 0.03, y * 0.12, 3);
      const under = Math.exp(-Math.abs(dx) / reach);
      const haze = low * (0.3 + 0.7 * under);
      let cr = mix(0.016, 0.44, haze) * veil;
      let cg = mix(0.032, 0.78, haze) * veil;
      let cb = mix(0.034, 0.7, haze) * veil;
      // the halo: a wide bloom, then close and bright
      const halo =
        Math.exp(-d / (22 * U)) * 0.22 + Math.exp(-d / (5 * U)) * 0.25;
      cr += halo * 0.7;
      cg += halo * 0.94;
      cb += halo * 0.86;
      // thin cloud crossing the moon, lit from behind
      const streak =
        smooth(0.58, 0.8, fbm(x * 0.012 + y * 0.01, y * 0.22, 4)) *
        smooth(HZ, HZ * 0.4, y);
      const lit = streak * 0.45 * Math.exp(-d / (10 * U));
      cr = mix(cr, 0.6, lit);
      cg = mix(cg, 0.74, lit);
      cb = mix(cb, 0.7, lit);
      if (d < MR + 0.8) {
        // the disc: cream, with faint maria
        const a = smooth(MR + 0.5, MR - 0.5, d);
        const maria = 0.9 + 0.1 * fbm(dx * 0.35, dy * 0.35 + 9, 2);
        cr = mix(cr, 1.02 * maria, a);
        cg = mix(cg, 1.0 * maria, a);
        cb = mix(cb, 0.85 * maria, a);
      }
      lift[k] = 0.035;
      // a sheet of mist lies on the water, thickest just at the waterline
      mistAmt[k] = 0.8 * Math.exp(-(((y - HZ + 1.5 * U) / (3.2 * U)) ** 2));

      const L = layer[k];
      if (L === FAR) {
        // far trees sit in the haze: darker than the sky behind, pale with distance
        const depth = 0.5 + 0.2 * smooth(HZ - 5 * U, HZ, y);
        cr *= depth;
        cg *= depth;
        cb *= depth;
        lift[k] = 0.02;
        mistAmt[k] = 0.65 * smooth(HZ - 8 * U, HZ, y);
      } else if (L === MID) {
        const edge = rim[k] * Math.exp(-d / (16 * U)) * 0.5;
        cr = 0.006 + edge * 0.6;
        cg = 0.014 + edge * 0.9;
        cb = 0.014 + edge * 0.82;
        lift[k] = 0;
        mistAmt[k] = 0.55 * smooth(HZ - 7 * U, HZ, y);
      } else if (L === NEAR) {
        const edge = rim[k] * (0.06 + 0.2 * Math.exp(-d / (40 * U)));
        cr = 0.004 + edge * 0.5;
        cg = 0.01 + edge * 0.8;
        cb = 0.01 + edge * 0.72;
        lift[k] = 0;
        mistAmt[k] = 0.12 * smooth(HZ - 4 * U, HZ, y);
      }
      sr[k] = cr;
      sg[k] = cg;
      sb[k] = cb;
    }
  }
  // below the horizon: water, apart from the frame trees standing in it
  for (let r = HZ; r < H; r++) {
    for (let x = 0; x < W; x++) {
      const k = r * W + x;
      if (layer[k] === NEAR) {
        const edge = rim[k] * 0.06;
        sr[k] = 0.004 + edge * 0.5;
        sg[k] = 0.01 + edge * 0.8;
        sb[k] = 0.01 + edge * 0.72;
        continue;
      }
      layer[k] = WATER;
      lift[k] = 0.02;
      mistAmt[k] = 0.5 * smooth(5 * U, 0, r - HZ);
    }
  }

  // --- tables the frames slide through -------------------------------------
  // drifting mist: wide soft noise that wraps, so it can drift forever
  const FW = 512;
  const fog = new Float32Array(FW * H);
  for (let r = 0; r < H; r++) {
    for (let u = 0; u < FW; u++) {
      fog[r * FW + u] = smooth(
        0.4,
        0.68,
        fbm(u * 0.018, (r * 0.12) / Math.max(U, 0.4), 4, FW * 0.018),
      );
    }
  }
  // lily pads: flat dark rounds on the water, squashed by perspective
  const pads = new Float32Array(N);
  for (let r = HZ + 1; r < H; r++) {
    const depth = (r - HZ) / (H - HZ);
    const sx = 0.06 / (0.25 + depth);
    for (let x = 0; x < W; x++) {
      const n = fbm(x * sx, r * sx * 3, 3);
      pads[r * W + x] = smooth(0.68, 0.74, n) * smooth(0.15, 0.45, depth);
    }
  }

  const flyCount = Math.round(Math.max(6, (2 * N) / 1000));
  const flies = Array.from({ length: flyCount }, (_, i) => ({
    x: hash(i, 11) * W,
    y: mix(HZ - 12 * U, H - 4 * U, hash(i, 12) ** 0.9),
    wander: (3 + hash(i, 13) * 6) * U,
    rate: 0.16 + hash(i, 14) * 0.22,
    phase: hash(i, 15),
    hover: (1.5 + hash(i, 16) * 5) * U,
    // most glow the brand teal, a few the yellow-green of real fireflies
    lime: hash(i, 17) > 0.75 ? 1 : 0,
  }));
  const glow = new Float32Array(N);
  const glowLime = new Float32Array(N);
  const glowCells: number[] = [];
  const addGlow = (fx: number, fy: number, b: number, lime: number) => {
    for (let r = Math.floor(fy - 2); r <= Math.ceil(fy + 2); r++) {
      if (r < 0 || r >= H) continue;
      for (let x = Math.floor(fx - 2); x <= Math.ceil(fx + 2); x++) {
        if (x < 0 || x >= W) continue;
        const d2 = (x + 0.5 - fx) ** 2 + (r + 0.5 - fy) ** 2;
        const v = b * (Math.exp(-d2 * 2.4) + Math.exp(-d2 / 1.6) * 0.14);
        if (v < 0.015) continue;
        const k = r * W + x;
        if (!glow[k]) glowCells.push(k);
        glow[k] += v;
        glowLime[k] = Math.max(glowLime[k], lime);
      }
    }
  };

  const moss = new Float32Array(N);
  const mossCells: number[] = [];

  return (t: number, glyph: Uint8Array, color: Uint8Array) => {
    // fireflies wander on slow loops and flash every few seconds
    for (const k of glowCells) glow[k] = glowLime[k] = 0;
    glowCells.length = 0;
    for (const f of flies) {
      const fx =
        f.x +
        f.wander *
          (Math.sin(t * 0.11 + f.phase * 40) +
            0.4 * Math.sin(t * 0.37 + f.phase * 13));
      const fy = f.y + f.wander * 0.25 * Math.sin(t * 0.17 + f.phase * 23);
      const cycle = (t * f.rate + f.phase) % 1;
      const b = smooth(0, 0.05, cycle) * smooth(0.3, 0.1, cycle);
      if (b < 0.02) continue;
      const wx = ((fx % W) + W) % W;
      addGlow(wx, fy, b, f.lime);
      // its reflection, as far under the surface as it hovers above it
      const ry = fy + 2 * f.hover;
      if (fy + f.hover > HZ && ry < H) addGlow(wx, ry, b * 0.3, f.lime);
    }

    // moss sways, more at the tips
    for (const k of mossCells) moss[k] = 0;
    mossCells.length = 0;
    for (const s of strands) {
      for (let i = 0; i < s.length; i++) {
        const along = i / Math.max(1, s.length);
        const sway =
          Math.sin(t * 0.6 + s.phase + along * 1.5) * along * along * 1.6;
        const x = Math.round(s.x + sway);
        const r = Math.floor(s.top + i);
        if (x < 0 || x >= W || r < 0 || r >= H) continue;
        const k = r * W + x;
        if (!moss[k]) mossCells.push(k);
        moss[k] = Math.max(moss[k], 1 - 0.7 * along);
      }
    }

    const drift = t * 1.1;
    for (let r = 0; r < H; r++) {
      const y = r + 0.5;
      const fogRow = r * FW;
      const depth = (r - HZ) / Math.max(1, H - HZ);
      for (let x = 0; x < W; x++) {
        const k = r * W + x;
        let cr: number;
        let cg: number;
        let cb: number;
        let floor = lift[k];
        if (layer[k] !== WATER) {
          cr = sr[k];
          cg = sg[k];
          cb = sb[k];
          if (layer[k] === SKY && r < HZ * 0.65 && hash(x, r * 7 + 1) > 0.993) {
            const tw =
              0.5 +
              0.5 * Math.sin(t * (0.7 + hash(r, x) * 1.8) + hash(x, r) * 6.28);
            const star = tw * 0.5 * smooth(HZ * 0.65, HZ * 0.1, y);
            cr = Math.max(cr, star * 0.85);
            cg = Math.max(cg, star * 0.95);
            cb = Math.max(cb, star * 0.92);
          }
        } else {
          // the water mirrors the scene above, broken by moving ripples
          const amp = 0.8 + depth * 5;
          const wave = noise((x * 0.06) / (0.3 + depth), r * 0.8 - t * 0.55);
          const ripple = (wave - 0.5) * 2 * amp;
          const mirror = Math.min(
            HZ - 1,
            Math.max(0, Math.round(2 * HZ - y - 0.5 + ripple * 0.15)),
          );
          const mx = Math.min(W - 1, Math.max(0, Math.round(x + ripple)));
          const m = mirror * W + mx;
          // the troughs between ripples show the dark sky instead
          const trough =
            0.55 + 0.45 * smooth(0.25, 0.6, noise(x * 0.03, r * 1.3 + t * 0.4));
          const keep = (0.6 - 0.32 * depth) * trough;
          cr = 0.005 + sr[m] * keep;
          cg = 0.012 + sg[m] * keep;
          cb = 0.014 + sb[m] * keep;
          // the moon's path: glints scattered under it, widening toward us
          const half = MR * 0.8 + (r - HZ) * 0.35;
          const off = Math.abs(x + 0.5 - MX);
          if (off < half * 1.5) {
            const n = noise(x * 0.22, r * 1.7 + t * 0.9);
            const glint =
              smooth(0.62, 0.86, n) *
              smooth(half * 1.5, half * 0.2, off) *
              (0.75 - 0.45 * depth);
            cr += glint * 0.9;
            cg += glint * 0.96;
            cb += glint * 0.84;
          }
          const pad = pads[k];
          if (pad > 0.01) {
            // a lily pad hides the reflection under it, holding a dull sheen
            const sheen = 0.04 + 0.05 * noise(x * 0.5, r * 0.8);
            cr = mix(cr, sheen * 0.5, pad);
            cg = mix(cg, sheen, pad);
            cb = mix(cb, sheen * 0.62, pad);
          }
        }

        // mist drifts across, brighter where the moon lights it
        const ma = mistAmt[k];
        if (ma > 0.01) {
          const u = x + drift * (0.6 + (r / H) * 0.8);
          const ui = Math.floor(u);
          const uf = u - ui;
          const f0 = fog[fogRow + (ui % FW)];
          const f1 = fog[fogRow + ((ui + 1) % FW)];
          const a = (0.3 + 0.7 * (f0 + (f1 - f0) * uf)) * ma;
          const lum = 0.42 + 0.5 * Math.exp(-Math.abs(x + 0.5 - MX) / reach);
          cr = mix(cr, lum * 0.78, a);
          cg = mix(cg, lum, a);
          cb = mix(cb, lum * 0.92, a);
        }

        const mo = moss[k];
        if (mo) {
          // moss hangs dark against the glow
          const shade = 0.05 + 0.05 * mo;
          const a = 0.7 + 0.3 * mo;
          cr = mix(cr, shade * 0.82, a);
          cg = mix(cg, shade, a);
          cb = mix(cb, shade * 0.86, a);
          floor = 0;
        }

        const gl = glow[k];
        if (gl) {
          const lime = glowLime[k];
          cr += gl * mix(0.2, 0.75, lime);
          cg += gl * mix(0.92, 0.95, lime);
          cb += gl * mix(0.74, 0.5, lime);
          floor = Math.max(floor, Math.min(0.35, gl * 0.8));
        }
        halftone(glyph, color, k, x, r, cr, cg, cb, floor);
      }
    }
  };
}
