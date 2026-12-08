"use client";

import { type HTMLAttributes, useEffect, useState } from "react";
import { cn } from "@/lib/cn";

/**
 * True once the element has scrolled into view, and from then on. Straight
 * away for anyone who prefers reduced motion.
 */
export function useInView(threshold = 0.2) {
  const [node, setNode] = useState<HTMLElement | null>(null);
  const [inView, setInView] = useState(false);

  useEffect(() => {
    if (!node || inView) return;
    if (matchMedia("(prefers-reduced-motion: reduce)").matches) {
      setInView(true);
      return;
    }
    const io = new IntersectionObserver(
      ([entry]) => {
        if (entry?.isIntersecting) setInView(true);
      },
      { threshold },
    );
    io.observe(node);
    return () => io.disconnect();
  }, [node, inView, threshold]);

  return [setNode, inView] as const;
}

interface InViewProps extends HTMLAttributes<HTMLElement> {
  as?: "section" | "div";
}

/** Adds `in-view` to its class list once scrolled into view. */
export function InView({ as: Tag = "div", className, ...rest }: InViewProps) {
  const [ref, inView] = useInView();
  return (
    <Tag ref={ref} className={cn(className, inView && "in-view")} {...rest} />
  );
}
