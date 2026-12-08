/**
 * A bayou seen from above at night. The water holds the moonlit sky, so the
 * channels shine against dark marsh, with ripples and glints carried along by
 * the current. Cypress crowns stand on the banks, mist drifts over, and
 * fireflies blink above it all.
 *
 * Each scene only decides where the water runs; everything else is shared.
 */
import {
  clamp,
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
  // marsh, dark to moonlit green
  "#141c1a",
  "#16231d",
  "#1c2d25",
  "#23392e",
  "#2c4638",
  "#365443",
  "#42644f",
  "#52775e",
  // the moonlit teal of the water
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
  // firefly light
  "#2fd4b0",
  "#65e3c5",
] as const;

/**
 * Where the water runs: for every cell, its distance from the middle of the
 * nearest channel in half channel widths, so anything under 1 is water.
 */
type Water = (W: number, H: number, seed: number) => Float32Array;

function aerial(water: Water): Scene {
  return {
    glyphs: DOTS,
    palette: PALETTE,
    still: 3,
    build(W, H, seed) {
      const N = W * H;
      const halftone = createHalftone(PALETTE);
      const near = water(W, H, seed);
      const s = seed * 977; // shifts every random choice below

      // --- the marsh: dark grass, reeds at the water, cypress crowns ------
      const mr = new Float32Array(N);
      const mg = new Float32Array(N);
      const mb = new Float32Array(N);
      for (let r = 0; r < H; r++) {
        for (let x = 0; x < W; x++) {
          const k = r * W + x;
          const grass = fbm(x * 0.08 + s, r * 0.2, 3);
          let v =
            (0.03 + 0.06 * smooth(0.4, 0.75, grass)) *
            (hash(x, r * 3) > 0.55 ? 1 : 0.55);
          // reeds stand along the banks
          if (near[k] < 1.6 && hash(x * 7, r) > 0.62) v += 0.07;
          mr[k] = v * 0.6;
          mg[k] = v;
          mb[k] = v * 0.8;
        }
      }
      const crowns = Math.round(N / 70);
      for (let i = 0; i < crowns; i++) {
        const cx = hash(i + s, 1) * W;
        const cy = hash(i + s, 2) * H;
        const rad = 1.4 + hash(i + s, 3) * 2.4;
        for (let r = Math.floor(cy - rad - 2); r <= cy + rad + 2; r++) {
          for (let x = Math.floor(cx - rad - 3); x <= cx + rad + 2; x++) {
            if (x < 0 || x >= W || r < 0 || r >= H) continue;
            const k = r * W + x;
            if (near[k] < 1.3) continue; // nothing grows in the water
            const dx = (x + 0.5 - cx) / rad;
            const dy = (r + 0.5 - cy) / rad;
            const d =
              Math.sqrt(dx * dx + dy * dy) *
              (0.85 + 0.3 * noise(x * 0.8, r * 0.8 + i));
            if (d > 1) {
              // its shadow falls down and to the left, away from the moon
              const sx = dx + 0.5;
              const sy = dy - 0.35;
              if (sx * sx + sy * sy < 1) {
                mr[k] *= 0.4;
                mg[k] *= 0.4;
                mb[k] *= 0.4;
              }
              continue;
            }
            // a dome of foliage lit from the upper right
            const lit = clamp(0.5 + 0.5 * (dx * 0.6 - dy * 0.8));
            const v = 0.09 + 0.3 * lit * (0.7 + 0.3 * noise(x * 1.3, r * 1.3));
            mr[k] = v * 0.62;
            mg[k] = v;
            mb[k] = v * 0.76;
          }
        }
      }

      // mist, wrapping so it can drift forever
      const FW = 512;
      const mist = new Float32Array(FW * H);
      for (let r = 0; r < H; r++) {
        for (let u = 0; u < FW; u++) {
          mist[r * FW + u] =
            smooth(0.5, 0.75, fbm(u * 0.025, r * 0.08, 4, FW * 0.025)) * 0.2;
        }
      }

      // the band fades out at its top and bottom edges into the page
      const fade = Float32Array.from({ length: H }, (_, r) => {
        const v = (r + 0.5) / H;
        return 0.15 + 0.85 * smooth(0, 0.25, v) * smooth(1, 0.75, v);
      });

      const flies = Array.from(
        { length: Math.max(4, Math.round(N / 700)) },
        (_, i) => ({
          x: hash(i + s, 21) * W,
          y: hash(i + s, 22) * H,
          rate: 0.18 + hash(i, 23) * 0.25,
          phase: hash(i, 24),
        }),
      );

      return (t, glyph, color) => {
        const flow = t * 6; // the current, in cells a second
        const drift = Math.floor(t * 2.2);
        for (let r = 0; r < H; r++) {
          for (let x = 0; x < W; x++) {
            const k = r * W + x;
            const d = near[k];
            let cr = mr[k];
            let cg = mg[k];
            let cb = mb[k];
            let floor = 0.02;
            if (d < 1) {
              // bright down the middle, darker at the banks
              const mid = 1 - d * d;
              const ripple = noise((x - flow) * 0.11, r * 0.5 + 7);
              const glint = smooth(
                0.68,
                0.9,
                noise((x - flow * 1.4) * 0.2, r * 0.9 + 31),
              );
              let v =
                (0.46 + 0.16 * mid) * (0.66 + 0.34 * smooth(0.25, 0.6, ripple));
              v += 0.36 * glint * mid;
              v *= mix(1, 0.4, smooth(0.72, 1, d));
              cr = v * 0.52;
              cg = v;
              cb = v * 0.87;
              floor = 0.04;
            }
            const m = mist[r * FW + ((x + drift) % FW)];
            const f = fade[r];
            halftone(
              glyph,
              color,
              k,
              x,
              r,
              mix(cr, 0.32, m) * f,
              mix(cg, 0.5, m) * f,
              mix(cb, 0.46, m) * f,
              floor * f,
            );
          }
        }
        // a firefly is a single bright dot while it flashes
        for (const f of flies) {
          const cycle = (t * f.rate + f.phase) % 1;
          const b = smooth(0, 0.05, cycle) * smooth(0.3, 0.1, cycle);
          if (b < 0.3) continue;
          const x = Math.round(f.x + 3 * Math.sin(t * 0.2 + f.phase * 30));
          const r = Math.round(f.y + 1.5 * Math.sin(t * 0.27 + f.phase * 17));
          if (x < 0 || x >= W || r < 0 || r >= H) continue;
          halftone(
            glyph,
            color,
            r * W + x,
            x,
            r,
            0.2 * b,
            0.85 * b,
            0.68 * b,
            0.5,
          );
        }
      };
    },
  };
}

// Forks, left to right: where each starts, how far apart its two arms end up
// (as a share of the height), and over how much of the width they part.
const FORKS = [
  { at: 0.2, gap: 0.21, over: 0.22 },
  { at: 0.48, gap: 0.12, over: 0.18 },
  { at: 0.62, gap: 0.12, over: 0.18 },
];
// Each channel's turn at each fork: -1 up, 1 down, 0 not its fork.
const CHANNELS = [
  [-1, -1, 0],
  [-1, 1, 0],
  [1, 0, -1],
  [1, 0, 1],
];

/**
 * One channel comes in from the left and forks, and forks again, into four
 * that run out to the right: one warm base and the workspaces it spawns.
 * Every channel is a path across the band; they share one course until their
 * first fork, so the water is simply wherever any path is near.
 */
export const fork = aerial((W, H) => {
  const course = CHANNELS.map((turns, c) =>
    Float32Array.from({ length: W }, (_, x) => {
      const u = x / W;
      let y = 0.5 + 0.05 * Math.sin(u * 7 + 0.6);
      let parted = 0;
      turns.forEach((turn, f) => {
        const { at, gap, over } = FORKS[f];
        const k = smooth(at, at + over, u);
        y += turn * gap * k;
        if (turn) parted = Math.max(parted, k);
      });
      // once a channel has its own course it meanders on its own
      y += parted * 0.025 * Math.sin(u * 16 + c * 2.1);
      return y * H;
    }),
  );
  // channels narrow after each fork
  const width = Float32Array.from({ length: W }, (_, x) => {
    const u = x / W;
    const first = smooth(FORKS[0].at, FORKS[0].at + 0.1, u);
    const second = smooth(FORKS[1].at, FORKS[1].at + 0.1, u);
    return (
      H * (0.24 - 0.07 * first - 0.05 * second) * (0.9 + 0.2 * noise(u * 9, 3))
    );
  });

  const near = new Float32Array(W * H).fill(9);
  for (const path of course) {
    for (let x = 0; x < W; x++) {
      const slope =
        (path[Math.min(W - 1, x + 1)] - path[Math.max(0, x - 1)]) / 2;
      const across = Math.sqrt(1 + slope * slope);
      for (let r = 0; r < H; r++) {
        const d = Math.abs(r + 0.5 - path[x]) / across / (width[x] / 2);
        const k = r * W + x;
        if (d < near[k]) near[k] = d;
      }
    }
  }
  return near;
});

/**
 * A maze of waterways winding across the band, parting around islands and
 * meeting again. The channels follow contours of a field stretched along the
 * band, so they run mostly sideways and never end.
 */
export const maze = aerial((W, H, seed) => {
  const field = new Float32Array(W * H);
  for (let r = 0; r < H; r++) {
    for (let x = 0; x < W; x++)
      field[r * W + x] = fbm(x * 0.03 + seed * 41, r * 0.1 + 11, 2);
  }
  const at = (x: number, r: number) =>
    field[
      Math.min(H - 1, Math.max(0, r)) * W + Math.min(W - 1, Math.max(0, x))
    ];

  const near = new Float32Array(W * H);
  for (let r = 0; r < H; r++) {
    for (let x = 0; x < W; x++) {
      // distance to the contour, in cells, from the field's local slope
      const slope =
        Math.hypot(at(x + 1, r) - at(x - 1, r), at(x, r + 1) - at(x, r - 1)) /
        2;
      const half = 1.3 + 1 * noise(x * 0.05, r * 0.1 + 40);
      near[r * W + x] = Math.abs(at(x, r) - 0.5) / (slope + 0.004) / half;
    }
  }
  return near;
});
