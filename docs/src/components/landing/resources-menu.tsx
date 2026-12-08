"use client";

import Link from "next/link";
import { useEffect, useRef, useState } from "react";
import { githubRepoUrl } from "@/lib/shared";

const RESOURCE_LINKS = [
  { label: "Architecture", href: "/docs/architecture", external: false },
  { label: "Configuration", href: "/docs/configuration", external: false },
  { label: "Safety & Burn", href: "/docs/safety", external: false },
  { label: "Claude Code Hooks", href: "/docs/claude-code", external: false },
  { label: "GitHub", href: githubRepoUrl, external: true },
] as const;

export function ResourcesMenu() {
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;

    function handlePointerDown(event: MouseEvent) {
      if (wrapRef.current && !wrapRef.current.contains(event.target as Node)) {
        setOpen(false);
      }
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        setOpen(false);
      }
    }

    document.addEventListener("mousedown", handlePointerDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("mousedown", handlePointerDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [open]);

  return (
    <div ref={wrapRef} className="resources-wrap">
      <button
        type="button"
        className="nav-link"
        aria-expanded={open}
        aria-haspopup="menu"
        onClick={() => setOpen((prev) => !prev)}
      >
        <span>Resources</span>
        <svg
          className={open ? "nav-chevron open" : "nav-chevron"}
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
        >
          <polyline points="6 9 12 15 18 9" />
        </svg>
      </button>

      {open ? (
        <div className="resources-menu" role="menu">
          {RESOURCE_LINKS.map((item) =>
            item.external ? (
              <a
                key={item.href}
                href={item.href}
                target="_blank"
                rel="noreferrer"
                className="resources-item"
                role="menuitem"
                onClick={() => setOpen(false)}
              >
                <span>{item.label}</span>
                <svg
                  width="12"
                  height="12"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.75"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  aria-hidden="true"
                >
                  <line x1="7" y1="17" x2="17" y2="7" />
                  <polyline points="7 7 17 7 17 17" />
                </svg>
              </a>
            ) : (
              <Link
                key={item.href}
                href={item.href}
                className="resources-item"
                role="menuitem"
                onClick={() => setOpen(false)}
              >
                <span>{item.label}</span>
              </Link>
            ),
          )}
        </div>
      ) : null}
    </div>
  );
}
