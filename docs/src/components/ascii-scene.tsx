"use client";

import { useEffect, useRef } from "react";
import { mountScene } from "@/lib/ascii/mount";
import { fork, maze } from "@/lib/ascii/scenes/aerial";
import { night } from "@/lib/ascii/scenes/night";

// Scenes are picked by name: their build functions cannot cross from a server
// component into this one as props.
const scenes = { night, fork, maze };

export type SceneName = keyof typeof scenes;

interface AsciiSceneProps {
  scene: SceneName;
  /** What the picture shows, for screen readers. */
  label: string;
  /** Cell size in CSS pixels. */
  cell?: number;
  fps?: number;
  /** Picks the version of the scene, for scenes that vary. */
  seed?: number;
  className?: string;
}

export function AsciiScene({
  scene,
  label,
  cell = 7,
  fps = 15,
  seed = 0,
  className,
}: AsciiSceneProps) {
  const ref = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = ref.current;
    if (!canvas) return;
    return mountScene(canvas, scenes[scene], { cell, fps, seed });
  }, [scene, cell, fps, seed]);

  return (
    <canvas ref={ref} role="img" aria-label={label} className={className} />
  );
}
