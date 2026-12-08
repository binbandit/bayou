"use client";

import { useEffect, useRef } from "react";

export function HeroCanvas() {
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
    let visible = true;
    let time = 0;
    let frameId = 0;

    function drawHero(t: number) {
      if (!ctx || width === 0 || height === 0) return;

      ctx.fillStyle = "#0f120f";
      ctx.fillRect(0, 0, width, height);

      const ribbons = 11;
      for (let i = 0; i < ribbons; i++) {
        const norm = i / (ribbons - 1);
        ctx.save();
        ctx.beginPath();

        const steps = 48;
        const baseOffset = (norm - 0.15) * (height * 1.15);
        for (let s = 0; s <= steps; s++) {
          const u = s / steps;
          const x = u * (width * 1.2) - width * 0.1;
          const diag = (1 - u) * height * 0.65 - height * 0.15;
          const wave =
            Math.sin(u * 5.2 + t * 0.6 + i * 0.75) * (18 + i * 2.2) +
            Math.cos(u * 2.8 - t * 0.4 + i * 0.5) * 12;
          const y = baseOffset + diag + wave;
          if (s === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        }

        const grad = ctx.createLinearGradient(0, height, width, 0);
        grad.addColorStop(0, "rgba(15, 18, 15, 0)");
        grad.addColorStop(0.25, "rgba(31, 94, 54, 0.35)");
        grad.addColorStop(0.55, "rgba(62, 157, 85, 0.55)");
        grad.addColorStop(0.75, "rgba(124, 201, 138, 0.72)");
        grad.addColorStop(
          0.88,
          i % 3 === 0
            ? "rgba(218, 224, 198, 0.68)"
            : "rgba(245, 246, 244, 0.55)",
        );
        grad.addColorStop(1, "rgba(15, 18, 15, 0)");

        ctx.strokeStyle = grad;
        ctx.lineWidth = 26 + Math.sin(i * 1.3 + t * 0.3) * 8;
        ctx.lineCap = "round";
        ctx.filter = "blur(12px)";
        ctx.stroke();
        ctx.restore();
      }

      const vig = ctx.createRadialGradient(
        width * 0.5,
        height * 0.5,
        width * 0.18,
        width * 0.5,
        height * 0.5,
        width * 0.65,
      );
      vig.addColorStop(0, "rgba(9, 11, 9, 0)");
      vig.addColorStop(1, "rgba(9, 11, 9, 0.88)");
      ctx.fillStyle = vig;
      ctx.fillRect(0, 0, width, height);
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
      drawHero(time);
    }

    resize();

    const resizeObserver =
      "ResizeObserver" in window ? new ResizeObserver(resize) : null;
    resizeObserver?.observe(parent);

    const intersectionObserver =
      "IntersectionObserver" in window
        ? new IntersectionObserver((entries) => {
            const first = entries[0];
            if (first) visible = first.isIntersecting;
          })
        : null;
    intersectionObserver?.observe(canvas);

    if (!reducedMotion) {
      const tick = () => {
        if (visible && !document.hidden) {
          time += 0.014;
          drawHero(time);
        }
        frameId = requestAnimationFrame(tick);
      };
      frameId = requestAnimationFrame(tick);
    }

    return () => {
      if (frameId) cancelAnimationFrame(frameId);
      resizeObserver?.disconnect();
      intersectionObserver?.disconnect();
    };
  }, []);

  return <canvas ref={canvasRef} className="hero-canvas" />;
}
