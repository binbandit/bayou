"use client";

import { useEffect, useRef } from "react";

export function EcosystemCanvas() {
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    const parent = canvas?.parentElement;
    if (!canvas || !parent) return;

    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const reducedMotion = window.matchMedia(
      "(prefers-reduced-motion: reduce)",
    ).matches;
    let width = 0;
    let height = 0;
    let dpr = 1;
    let brightness = reducedMotion ? 1 : 0.25;
    let started = reducedMotion;
    let frameId = 0;

    function drawEco() {
      if (!ctx || width === 0 || height === 0) return;

      ctx.fillStyle = "#0d100d";
      ctx.fillRect(0, 0, width, height);

      ctx.strokeStyle = "rgba(255, 255, 255, 0.04)";
      ctx.lineWidth = 1;
      ctx.beginPath();
      for (let x = 24; x < width; x += 24) {
        ctx.moveTo(x + 0.5, 0);
        ctx.lineTo(x + 0.5, height);
      }
      for (let y = 24; y < height; y += 24) {
        ctx.moveTo(0, y + 0.5);
        ctx.lineTo(width, y + 0.5);
      }
      ctx.stroke();

      ctx.save();
      ctx.globalAlpha = brightness;

      const g1 = ctx.createLinearGradient(0, 0, width, height);
      g1.addColorStop(0, "rgba(13, 16, 13, 0)");
      g1.addColorStop(0.2, "rgba(124, 201, 138, 0.85)");
      g1.addColorStop(0.5, "rgba(245, 246, 244, 0.95)");
      g1.addColorStop(0.8, "rgba(62, 157, 85, 0.85)");
      g1.addColorStop(1, "rgba(13, 16, 13, 0)");

      ctx.strokeStyle = g1;
      ctx.lineWidth = width * 0.13;
      ctx.lineCap = "round";
      ctx.filter = "blur(14px)";
      ctx.beginPath();
      ctx.moveTo(width * 0.08, height * 0.08);
      ctx.quadraticCurveTo(
        width * 0.5,
        height * 0.48,
        width * 0.92,
        height * 0.92,
      );
      ctx.stroke();

      const g2 = ctx.createLinearGradient(0, height, width, 0);
      g2.addColorStop(0, "rgba(13, 16, 13, 0)");
      g2.addColorStop(0.25, "rgba(31, 94, 54, 0.9)");
      g2.addColorStop(0.5, "rgba(245, 246, 244, 0.92)");
      g2.addColorStop(0.75, "rgba(47, 143, 79, 0.9)");
      g2.addColorStop(1, "rgba(13, 16, 13, 0)");

      ctx.strokeStyle = g2;
      ctx.lineWidth = width * 0.13;
      ctx.beginPath();
      ctx.moveTo(width * 0.08, height * 0.92);
      ctx.quadraticCurveTo(
        width * 0.5,
        height * 0.52,
        width * 0.92,
        height * 0.08,
      );
      ctx.stroke();

      ctx.filter = "blur(22px)";
      const centerGlow = ctx.createRadialGradient(
        width * 0.5,
        height * 0.5,
        2,
        width * 0.5,
        height * 0.5,
        width * 0.22,
      );
      centerGlow.addColorStop(0, "rgba(245, 246, 244, 0.95)");
      centerGlow.addColorStop(0.5, "rgba(124, 201, 138, 0.45)");
      centerGlow.addColorStop(1, "rgba(13, 16, 13, 0)");
      ctx.fillStyle = centerGlow;
      ctx.fillRect(0, 0, width, height);

      ctx.restore();
    }

    function resize() {
      if (!canvas || !parent || !ctx) return;
      const rect = parent.getBoundingClientRect();
      dpr = Math.min(window.devicePixelRatio || 1, 2);
      width = Math.max(1, Math.floor(rect.width));
      height = Math.max(1, Math.floor(rect.height));
      canvas.width = width * dpr;
      canvas.height = height * dpr;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      drawEco();
    }

    resize();

    const resizeObserver =
      "ResizeObserver" in window ? new ResizeObserver(resize) : null;
    resizeObserver?.observe(parent);

    const intersectionObserver =
      !reducedMotion && "IntersectionObserver" in window
        ? new IntersectionObserver(
            (entries) => {
              const first = entries[0];
              if (first?.isIntersecting && !started) {
                started = true;
                const start = performance.now();
                const brighten = (now: number) => {
                  const p = Math.min(1, (now - start) / 800);
                  brightness = 0.25 + 0.75 * (1 - (1 - p) ** 3);
                  drawEco();
                  if (p < 1) {
                    frameId = requestAnimationFrame(brighten);
                  }
                };
                frameId = requestAnimationFrame(brighten);
                intersectionObserver?.disconnect();
              }
            },
            { threshold: 0.25 },
          )
        : null;
    intersectionObserver?.observe(canvas);

    return () => {
      if (frameId) cancelAnimationFrame(frameId);
      resizeObserver?.disconnect();
      intersectionObserver?.disconnect();
    };
  }, []);

  return <canvas ref={canvasRef} className="ecosystem-canvas" />;
}
