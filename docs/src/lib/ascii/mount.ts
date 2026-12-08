import type { Scene } from "@/lib/ascii/kit";

export interface MountOptions {
  /** Cell size in CSS pixels. Cells are square. */
  cell: number;
  fps: number;
  /** Picks the version of the scene, for scenes that vary. */
  seed: number;
}

// The halftone dots are drawn as discs rather than font glyphs, so they are the
// same size on every platform whatever monospace face is installed. Radii are
// a share of the cell.
const DISC: Record<string, number> = { "·": 0.13, "•": 0.24, "●": 0.39 };

/**
 * Plays `scene` on `canvas`, filling the canvas's CSS box with square cells.
 * Each (glyph, colour) pair is drawn once into an atlas and copied into the
 * cells that show it; a frame only redraws the cells that changed. Animation
 * runs while the canvas is on screen and the tab is visible, and holds a
 * single still frame for anyone who prefers reduced motion. Returns a cleanup.
 */
export function mountScene(
  canvas: HTMLCanvasElement,
  scene: Scene,
  { cell, fps, seed }: MountOptions,
): () => void {
  const ctx = canvas.getContext("2d");
  if (!ctx) return () => {};
  const atlas = document.createElement("canvas");
  const actx = atlas.getContext("2d");
  if (!actx) return () => {};

  const glyphCount = scene.glyphs.length;
  const colorCount = scene.palette.length;
  const reduce = matchMedia("(prefers-reduced-motion: reduce)");

  let cols = 0;
  let rows = 0;
  let slot = 0; // atlas slot edge in device pixels
  let xs = new Int32Array(0); // whole-pixel column edges
  let ys = new Int32Array(0);
  let glyph = new Uint8Array(0);
  let color = new Uint8Array(0);
  let shownGlyph = new Uint8Array(0);
  let shownColor = new Uint8Array(0);
  let drawn = new Uint8Array(0); // which atlas slots hold their glyph yet
  let paint: ReturnType<Scene["build"]> | null = null;
  let full = true;
  let t = reduce.matches ? scene.still : 0;

  const layout = () => {
    const width = canvas.clientWidth;
    const height = canvas.clientHeight;
    if (!width || !height) return false;
    const dpr = window.devicePixelRatio || 1;
    const px = cell * dpr;
    cols = Math.ceil(width / cell);
    rows = Math.ceil(height / cell);
    canvas.width = Math.round(width * dpr);
    canvas.height = Math.round(height * dpr);
    xs = Int32Array.from({ length: cols + 1 }, (_, i) => Math.round(i * px));
    ys = Int32Array.from({ length: rows + 1 }, (_, i) => Math.round(i * px));
    slot = Math.ceil(px) + 2;
    atlas.width = slot * glyphCount;
    atlas.height = slot * colorCount;
    actx.clearRect(0, 0, atlas.width, atlas.height);
    drawn = new Uint8Array(glyphCount * colorCount);
    glyph = new Uint8Array(cols * rows);
    color = new Uint8Array(cols * rows);
    shownGlyph = new Uint8Array(cols * rows);
    shownColor = new Uint8Array(cols * rows);
    paint = scene.build(cols, rows, seed);
    full = true;
    return true;
  };

  // Draws glyph `g` in colour `c` into its atlas slot, centred on the slot.
  const ensureSlot = (g: number, c: number) => {
    const key = c * glyphCount + g;
    if (drawn[key]) return;
    drawn[key] = 1;
    const px = (xs[1] ?? slot - 2) - xs[0];
    const cx = g * slot + slot / 2;
    const cy = c * slot + slot / 2;
    const ch = scene.glyphs[g];
    actx.fillStyle = scene.palette[c];
    const disc = DISC[ch];
    if (disc) {
      actx.beginPath();
      actx.arc(cx, cy, Math.max(0.6, disc * px), 0, Math.PI * 2);
      actx.fill();
      return;
    }
    const family = getComputedStyle(canvas).fontFamily || "monospace";
    actx.font = `${px / 0.6}px ${family}`;
    actx.textAlign = "center";
    actx.textBaseline = "middle";
    actx.fillText(ch, cx, cy);
  };

  const draw = () => {
    if (!paint) return;
    paint(t, glyph, color);
    if (full) ctx.clearRect(0, 0, canvas.width, canvas.height);
    for (let row = 0, k = 0; row < rows; row++) {
      const y0 = ys[row];
      const h = ys[row + 1] - y0;
      for (let col = 0; col < cols; col++, k++) {
        const g = glyph[k];
        const c = color[k];
        if (!full && g === shownGlyph[k] && (g === 0 || c === shownColor[k])) {
          continue;
        }
        const x0 = xs[col];
        const w = xs[col + 1] - x0;
        if (!full) ctx.clearRect(x0, y0, w, h);
        if (g) {
          ensureSlot(g, c);
          // Copy the cell-sized middle of the slot so cells tile exactly.
          const sx = g * slot + Math.round((slot - w) / 2);
          const sy = c * slot + Math.round((slot - h) / 2);
          ctx.drawImage(atlas, sx, sy, w, h, x0, y0, w, h);
        }
      }
    }
    shownGlyph.set(glyph);
    shownColor.set(color);
    full = false;
  };

  let visible = false;
  let raf = 0;
  let last = 0;
  const tick = (now: number) => {
    raf = requestAnimationFrame(tick);
    const dt = now - last;
    if (dt < 1000 / fps - 2) return;
    last = now;
    t += Math.min(dt, 100) / 1000;
    draw();
  };
  const run = () => {
    const go = visible && !document.hidden && !reduce.matches;
    if (go && !raf) {
      last = performance.now();
      raf = requestAnimationFrame(tick);
    } else if (!go && raf) {
      cancelAnimationFrame(raf);
      raf = 0;
    }
  };
  const onReduce = () => {
    if (reduce.matches) t = scene.still;
    draw();
    run();
  };

  let size = "";
  const resize = new ResizeObserver(() => {
    const next = `${canvas.clientWidth}x${canvas.clientHeight}x${devicePixelRatio}`;
    if (next === size) return;
    size = next;
    if (layout()) draw();
  });
  resize.observe(canvas);

  const io = new IntersectionObserver((entries) => {
    visible = entries[entries.length - 1].isIntersecting;
    run();
  });
  io.observe(canvas);

  document.addEventListener("visibilitychange", run);
  reduce.addEventListener("change", onReduce);

  return () => {
    cancelAnimationFrame(raf);
    raf = 0;
    resize.disconnect();
    io.disconnect();
    document.removeEventListener("visibilitychange", run);
    reduce.removeEventListener("change", onReduce);
  };
}
