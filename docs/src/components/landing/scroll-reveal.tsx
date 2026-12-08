"use client";

import { useEffect } from "react";

export function ScrollReveal() {
  useEffect(() => {
    const reducedMotion = window.matchMedia(
      "(prefers-reduced-motion: reduce)",
    ).matches;
    const observers: IntersectionObserver[] = [];
    const timers: ReturnType<typeof setTimeout>[] = [];

    const revealAll = () => {
      document
        .querySelectorAll(".reveal-row, .reveal-card, #diagram")
        .forEach((el) => {
          el.classList.add("in-view");
        });
    };

    if (reducedMotion || !("IntersectionObserver" in window)) {
      revealAll();
      return;
    }

    const diagram = document.getElementById("diagram");
    if (diagram) {
      const dObs = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            if (
              entry.isIntersecting ||
              entry.boundingClientRect.top < window.innerHeight
            ) {
              diagram.classList.add("in-view");
              const pulseTimer = setTimeout(() => {
                const boxes = diagram.querySelectorAll(".workspace-box");
                boxes.forEach((box) => {
                  box.classList.add("pulsed");
                  const clearPulse = setTimeout(() => {
                    box.classList.remove("pulsed");
                  }, 450);
                  timers.push(clearPulse);
                });
              }, 650);
              timers.push(pulseTimer);
              dObs.unobserve(diagram);
            }
          }
        },
        { threshold: 0.25 },
      );
      dObs.observe(diagram);
      observers.push(dObs);
    }

    const perfRows = document.querySelectorAll(".reveal-row");
    if (perfRows.length > 0) {
      const pObs = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            if (
              entry.isIntersecting ||
              entry.boundingClientRect.top < window.innerHeight
            ) {
              perfRows.forEach((row, idx) => {
                timers.push(
                  setTimeout(() => {
                    row.classList.add("in-view");
                  }, idx * 60),
                );
              });
              pObs.disconnect();
            }
          }
        },
        { threshold: 0.2 },
      );
      pObs.observe(perfRows[0]);
      observers.push(pObs);
    }

    const cards = document.querySelectorAll(".reveal-card");
    if (cards.length > 0) {
      const cObs = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            if (
              entry.isIntersecting ||
              entry.boundingClientRect.top < window.innerHeight
            ) {
              cards.forEach((card, idx) => {
                const row = Math.floor(idx / 2);
                timers.push(
                  setTimeout(() => {
                    card.classList.add("in-view");
                  }, row * 80),
                );
              });
              cObs.disconnect();
            }
          }
        },
        { threshold: 0.15 },
      );
      cObs.observe(cards[0]);
      observers.push(cObs);
    }

    return () => {
      observers.forEach((obs) => {
        obs.disconnect();
      });
      timers.forEach((timer) => {
        clearTimeout(timer);
      });
    };
  }, []);

  return null;
}
