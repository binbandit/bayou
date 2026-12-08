"use client";

import { useEffect, useRef, useState } from "react";
import { useInView } from "@/components/landing/in-view";
import { cn } from "@/lib/cn";
import { installCommand } from "@/lib/shared";

type Line = { comment: string } | { cmd: string };

const tabs = {
  cargo: {
    label: "Install with Cargo",
    lines: [
      { comment: "# Install bayou" },
      { cmd: installCommand },
      { comment: "# Register a repo once and seed its warm base" },
      { cmd: 'bayou init --warm-cmd "pnpm install --frozen-lockfile"' },
      { comment: "# Create a workspace for a feature" },
      { cmd: "bayou go feat/billing-fix" },
      { comment: "# Push HEAD to origin/feat/billing-fix" },
      { cmd: "bayou push" },
      { comment: "# Verify clean & pushed, then burn the workspace" },
      { cmd: "bayou burn" },
      { comment: "# Run an agent in a throwaway workspace" },
      { cmd: "bayou run -- claude" },
    ],
  },
  other: {
    label: "Other methods",
    lines: [
      { comment: "# Clone and install from source" },
      { cmd: "git clone https://github.com/binbandit/bayou && cd bayou" },
      { cmd: "cargo install --path ." },
      { comment: "# Initialize warm base image for your repo" },
      { cmd: "bayou init" },
      { comment: "# Sync base layer with zero downtime" },
      { cmd: "bayou sync" },
      { comment: "# Remount workspaces after reboot" },
      { cmd: "bayou resume" },
    ],
  },
} satisfies Record<string, { label: string; lines: Line[] }>;

type TabKey = keyof typeof tabs;

export function QuickStart() {
  const [active, setActive] = useState<TabKey>("cargo");
  // Bumped each time the lines should type in again, which remounts them.
  const [play, setPlay] = useState(0);
  const [termRef, termInView] = useInView();
  const [copied, setCopied] = useState(false);
  const copyTimer = useRef<ReturnType<typeof setTimeout>>(undefined);

  useEffect(() => {
    if (termInView) setPlay((n) => n || 1);
  }, [termInView]);

  useEffect(() => () => clearTimeout(copyTimer.current), []);

  const select = (key: TabKey) => {
    setActive(key);
    setPlay((n) => n + 1);
  };

  const copy = () => {
    navigator.clipboard
      ?.writeText(installCommand)
      .then(() => {
        setCopied(true);
        clearTimeout(copyTimer.current);
        copyTimer.current = setTimeout(() => setCopied(false), 1600);
      })
      .catch(() => {});
  };

  return (
    <div className="quickstart-grid">
      <div>
        <h2 className="section-title">
          Quick start.
          <span className="section-subtitle">Get up and running fast.</span>
        </h2>

        <div
          className="qs-tabs"
          role="tablist"
          aria-label="Installation methods"
        >
          {(Object.keys(tabs) as TabKey[]).map((key) => (
            <button
              key={key}
              type="button"
              role="tab"
              aria-selected={active === key}
              className={cn("qs-tab", active === key && "active")}
              onClick={() => select(key)}
            >
              {tabs[key].label}
            </button>
          ))}
        </div>

        <p className="install-note">
          Requires macOS 26+ (Tahoe) for ASIF disk images and shadow layers.
        </p>
      </div>

      <div className="terminal-card" ref={termRef}>
        <div className="terminal-header">
          <div className="terminal-dots" aria-hidden="true">
            <span className="terminal-dot" />
            <span className="terminal-dot" />
            <span className="terminal-dot" />
          </div>
          <button type="button" className="copy-btn" onClick={copy}>
            {copied ? "Copied" : "Copy install"}
          </button>
        </div>
        <div className="terminal-body" key={play}>
          {tabs[active].lines.map((line, i) => (
            <div
              key={"cmd" in line ? line.cmd : line.comment}
              className={cn(
                "term-line",
                "cmd" in line ? "term-cmd" : "term-comment",
                play > 0 && "typed",
              )}
              style={play > 0 ? { animationDelay: `${i * 60}ms` } : undefined}
            >
              {"cmd" in line ? (
                <>
                  <span className="term-prompt">$</span>
                  {line.cmd}
                </>
              ) : (
                line.comment
              )}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
