/**
 * The toolkit every ASCII scene is drawn with.
 *
 * A scene shades each cell of a square grid in linear-ish RGB (0..1, a little
 * over 1 allowed for highlights), then `halftone` turns that colour into one
 * glyph from " ·•●": the dot's size carries the brightness, an ordered dither
 * spreads the in-between levels, and the dot takes the palette entry nearest
 * its hue. The renderer only ever sees two byte arrays: glyph and colour.
 */

/** Paints one frame at `t` seconds into the glyph and colour buffers. */
export type Painter = (t: number, glyph: Uint8Array, color: Uint8Array) => void;

export interface Scene {
  /** Glyphs a frame may use, by index. Index 0 is always blank. */
  readonly glyphs: string;
  readonly palette: readonly string[];
  /** The moment shown, held still, when the viewer prefers reduced motion. */
  readonly still: number;
  /**
   * Lays out the scene for a grid of `cols` x `rows` square cells. Scenes
   * that vary use `seed` to pick which version to draw.
   */
  build(cols: number, rows: number, seed: number): Painter;
}

export const DOTS = " ·•●";

// How much of a cell each dot covers, relative to the biggest. Small dots are
// drawn in a brighter colour to make up for their size.
const COVER = [0, 0.28, 0.58, 1];

// 4x4 Bayer matrix, centred on zero, for the ordered dither.
const BAYER = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5].map(
  (v) => v / 16 - 0.47,
);

export function hash(x: number, y: number): number {
  let h = Math.imul(x | 0, 374761393) + Math.imul(y | 0, 668265263);
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
}

/** Smooth value noise in 0..1. With `period` > 0 it wraps every `period` cells in x. */
export function noise(x: number, y: number, period = 0): number {
  const xi = Math.floor(x);
  const yi = Math.floor(y);
  const fx = x - xi;
  const fy = y - yi;
  const u = fx * fx * (3 - 2 * fx);
  const v = fy * fy * (3 - 2 * fy);
  let x0 = xi;
  let x1 = xi + 1;
  if (period) {
    x0 = ((xi % period) + period) % period;
    x1 = (x0 + 1) % period;
  }
  const a = hash(x0, yi);
  const b = hash(x1, yi);
  const c = hash(x0, yi + 1);
  const d = hash(x1, yi + 1);
  return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
}

export function fbm(x: number, y: number, octaves: number, period = 0): number {
  let sum = 0;
  let norm = 0;
  let amp = 0.5;
  let freq = 1;
  for (let i = 0; i < octaves; i++) {
    sum += amp * noise(x * freq, y * freq, period * freq);
    norm += amp;
    amp *= 0.5;
    freq *= 2;
  }
  return sum / norm;
}

export const clamp = (v: number) => Math.min(1, Math.max(0, v));

/** Hermite step from 0 at `a` to 1 at `b` (either direction). */
export function smooth(a: number, b: number, v: number): number {
  const k = clamp((v - a) / (b - a));
  return k * k * (3 - 2 * k);
}

export const mix = (a: number, b: number, k: number) => a + (b - a) * k;

export type Halftone = (
  glyph: Uint8Array,
  color: Uint8Array,
  k: number,
  x: number,
  row: number,
  r: number,
  g: number,
  b: number,
  floor?: number,
) => void;

/**
 * Builds the shader that writes cell `k` as a halftone dot. `floor` lifts the
 * darkest cells so dark air still shows a faint grain of dots; leave it at 0
 * where something should read as a solid silhouette.
 */
export function createHalftone(palette: readonly string[]): Halftone {
  const rgb = palette.map((hex) =>
    [1, 3, 5].map((i) => Number.parseInt(hex.slice(i, i + 2), 16) / 255),
  );
  // Nearest palette entry for a colour quantised to 5 bits a channel.
  const memo = new Uint8Array(32768).fill(255);
  const nearest = (r: number, g: number, b: number) => {
    const key =
      (Math.min(31, (r * 31.99) | 0) << 10) |
      (Math.min(31, (g * 31.99) | 0) << 5) |
      Math.min(31, (b * 31.99) | 0);
    const hit = memo[key];
    if (hit !== 255) return hit;
    let best = 0;
    let bestDistance = Number.POSITIVE_INFINITY;
    for (let i = 0; i < rgb.length; i++) {
      const [pr, pg, pb] = rgb[i];
      const d = 0.3 * (pr - r) ** 2 + 0.5 * (pg - g) ** 2 + 0.2 * (pb - b) ** 2;
      if (d < bestDistance) {
        bestDistance = d;
        best = i;
      }
    }
    memo[key] = best;
    return best;
  };

  return (glyph, color, k, x, row, r, g, b, floor = 0) => {
    const peak = Math.max(r, g, b, 1e-4);
    const level = clamp(floor + (1 - floor) * peak ** 0.9 * 0.95);
    const step = Math.max(
      0,
      Math.min(3, Math.round(level * 3 + BAYER[(row & 3) * 4 + (x & 3)])),
    );
    glyph[k] = step;
    if (!step) return;
    // Normalise to the dot's own brightness: what the cell should give off,
    // spread over the area the dot actually covers.
    const want = Math.min(1, (level + 0.06) / COVER[step]);
    const scale =
      ((0.3 + 0.7 * want) * (0.45 + 0.55 * smooth(0.12, 0.5, level))) / peak;
    color[k] = nearest(clamp(r * scale), clamp(g * scale), clamp(b * scale));
  };
}
