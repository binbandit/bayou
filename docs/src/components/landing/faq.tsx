"use client";

import { useState } from "react";
import { cn } from "@/lib/cn";

const questions = [
  {
    q: "What is bayou?",
    a: "bayou is an open-source Rust CLI that creates O(1) copy-on-write ephemeral Git workspaces from a single warm base image - including source, node_modules, build caches, and .env - in about 0.03s when a spare is ready, or 0.3 to 0.5s without one.",
  },
  {
    q: "How is bayou different from git worktree?",
    a: "Each workspace gets an isolated .git sharing objects via alternates - no git worktree rot - and starts from the warm base image, dependencies and build caches included, through a copy-on-write shadow layer. bayou sync refreshes that base with zero downtime.",
  },
  {
    q: "Do I need to configure anything?",
    a: "Barely. Run bayou init once per repository to seed its warm base. Every workspace then gets deterministic BAYOU_SLOT and BAYOU_PORT variables, and bayou resume remounts them safely after a reboot.",
  },
  {
    q: "Is bayou only for AI agents?",
    a: "Not at all. While it includes drop-in Claude Code hooks (WorktreeCreate / WorktreeRemove) for parallel agents, human engineers use bayou go, bayou push, and bayou burn every day for instant feature branches and reviews.",
  },
  {
    q: "What platforms are supported?",
    a: "bayou v0.1 targets macOS 26+ (Tahoe), built on diskutil image ASIF disks with stacked shadow layers at native APFS speed, with no FUSE, no NFS, and zero sudo.",
  },
];

export function Faq() {
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set());

  const toggle = (i: number) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (!next.delete(i)) next.add(i);
      return next;
    });

  return (
    <div className="faq-list">
      {questions.map(({ q, a }, i) => (
        <div key={q} className={cn("faq-item", open.has(i) && "open")}>
          <button
            type="button"
            className="faq-trigger"
            aria-expanded={open.has(i)}
            onClick={() => toggle(i)}
          >
            <span>{q}</span>
            <span className="faq-plus" aria-hidden="true">
              +
            </span>
          </button>
          <div className="faq-panel">
            <div className="faq-answer-inner">
              <p className="faq-answer">{a}</p>
            </div>
          </div>
        </div>
      ))}
    </div>
  );
}
