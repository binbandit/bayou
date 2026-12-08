import Link from "next/link";
import { BayouMark } from "@/components/bayou-mark";
import { CopyInstallButton } from "@/components/landing/copy-install-button";
import { EcosystemCanvas } from "@/components/landing/ecosystem-canvas";
import { HeroCanvas } from "@/components/landing/hero-canvas";
import { ResourcesMenu } from "@/components/landing/resources-menu";
import { ScrollReveal } from "@/components/landing/scroll-reveal";
import { githubRepoUrl, installCommand } from "@/lib/shared";

export default function HomePage() {
  return (
    <div className="bayou-landing">
      <ScrollReveal />
      <div className="bayou-container">
        <header className="site-header">
          <Link href="/" className="brand" aria-label="bayou home">
            <BayouMark
              className="brand-mark"
              primaryColor="#d2d6d2"
              shadowColor="#2c342c"
            />
            <span className="brand-wordmark">
              bayou<span className="dot">.</span>
            </span>
          </Link>

          <nav className="nav-links" aria-label="Primary">
            <Link href="/docs" className="nav-link active">
              <span className="nav-dot" aria-hidden="true" />
              <span>Docs</span>
            </Link>
            <Link href="/docs/quick-start" className="nav-link">
              Quick Start
            </Link>
            <Link href="/docs/cli" className="nav-link">
              CLI Reference
            </Link>
            <ResourcesMenu />
          </nav>
        </header>

        <main>
          <section className="hero">
            <div className="version-pill">
              <span>v0.1 · MIT · macOS 26+</span>
              <span className="new-badge">New</span>
            </div>

            <h1 className="hero-headline">
              <span className="line-wrap line-1">
                <span className="line-inner">Ephemeral workspaces</span>
              </span>
              <span className="line-wrap line-2">
                <span className="line-inner">
                  <span className="dim">for parallel</span> agents
                </span>
              </span>
            </h1>

            <p className="hero-tagline">
              Fast, O(1) copy-on-write ephemeral Git workspaces for large
              monorepos and parallel AI coding agents.
            </p>

            <div className="hero-actions">
              <Link href="/docs" className="btn-pill btn-ghost">
                Documentation
              </Link>
              <Link href="/docs/quick-start" className="btn-pill btn-dark">
                <span>Quick Start</span>
                <svg
                  className="arrow-ne"
                  width="14"
                  height="14"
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
              </Link>
            </div>

            <div
              className="hero-visual-wrap"
              role="img"
              aria-label="Luminous diagonal waves of emerald and mint light rippling across a dark plane"
            >
              <HeroCanvas />
            </div>
          </section>

          <section className="section" aria-labelledby="how-it-works-heading">
            <h2 id="how-it-works-heading" className="section-heading centered">
              How it works
            </h2>

            <div className="diagram-wrap" id="diagram">
              <div className="base-layer">
                <span className="sync-dot" aria-hidden="true" />
                <div className="base-title-row">
                  <svg
                    className="icon-refresh"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    strokeWidth="1.75"
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    aria-hidden="true"
                  >
                    <polyline points="23 4 23 10 17 10" />
                    <path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10" />
                  </svg>
                  <span>1 base image</span>
                </div>
                <div className="base-sub">
                  ASIF sparse image + .git/objects (shared)
                </div>
                <div className="chip-row">
                  <span className="chip">node_modules</span>
                  <span className="chip">build cache</span>
                </div>
              </div>

              <div className="stems-row" aria-hidden="true">
                <div className="stem-col">
                  <div className="stem-line">
                    <span className="stem-pulse" />
                  </div>
                </div>
                <div className="stem-col">
                  <div className="stem-line">
                    <span className="stem-pulse" />
                  </div>
                </div>
              </div>

              <div className="workspace-grid">
                <div className="workspace-box workspace-box-a">
                  <div className="ws-name">Workspace A</div>
                  <div className="ws-cmd">bayou go feat/billing-fix</div>
                  <div className="ws-chips">
                    <span className="cmd-chip">agent editing…</span>
                    <span className="cmd-chip">+3 files</span>
                    <span className="cmd-chip">~8 MiB delta</span>
                  </div>
                </div>

                <div className="workspace-box workspace-box-b">
                  <div className="ws-name">Workspace B</div>
                  <div className="ws-cmd">bayou go fix/crash-1129</div>
                  <div className="ws-chips">
                    <span className="cmd-chip">agent editing…</span>
                    <span className="cmd-chip">+1 file</span>
                    <span className="cmd-chip">~5 MiB delta</span>
                  </div>
                </div>
              </div>
            </div>
          </section>

          <section className="section" aria-labelledby="performance-heading">
            <div className="perf-panel">
              <div>
                <h2 id="performance-heading" className="section-heading">
                  Performance proven
                </h2>
                <p className="perf-copy">
                  Not promises - measured benchmarks on Apple Silicon. Every
                  workspace spawn costs the same whether your repo has 10 files
                  or 10 million.
                </p>
              </div>

              <div className="perf-rows">
                <div className="perf-row reveal-row">
                  <span className="perf-figure">~650ms</span>
                  <div className="perf-desc">
                    <span>workspace spawn (warm base)</span>
                    <span>O(1) - same at 10K or 10M files</span>
                  </div>
                </div>

                <div className="perf-row reveal-row">
                  <span className="perf-figure">&lt;1ms</span>
                  <div className="perf-desc">
                    <span>shadow unlink (bayou burn)</span>
                    <span>kernel-level, no data movement</span>
                  </div>
                </div>

                <div className="perf-row reveal-row">
                  <span className="perf-figure">~2.4 GB/s</span>
                  <div className="perf-desc">
                    <span>native write speed</span>
                    <span>APFS + FSEvents, zero FUSE/NFS overhead</span>
                  </div>
                </div>

                <div className="perf-row reveal-row">
                  <span className="perf-figure">0</span>
                  <div className="perf-desc">
                    <span>git worktree rot</span>
                    <span>isolated .git/refs &amp; index per workspace</span>
                  </div>
                </div>

                <div className="perf-row reveal-row">
                  <span className="perf-figure">1</span>
                  <div className="perf-desc">
                    <span>warm base image</span>
                    <span>created once, reused infinitely</span>
                  </div>
                </div>
              </div>
            </div>
          </section>

          <section className="section" aria-labelledby="real-world-heading">
            <h2 id="real-world-heading" className="section-heading centered">
              Built for real world
            </h2>

            <div className="guarantees-grid">
              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Zero git worktree rot</h3>
                <p className="card-copy">
                  <strong>Isolated .git directories</strong> with shared objects
                  via alternates. Real local branches without branch-lock
                  conflicts. refs/bayou/* GC pins protect shared history.
                </p>
              </article>

              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Zero-downtime sync</h3>
                <p className="card-copy">
                  <strong>bayou sync updates the base</strong> via stacked
                  shadow layers - your active workspaces keep running while the
                  base updates underneath.
                </p>
              </article>

              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Instant, regardless of repo size</h3>
                <p className="card-copy">
                  <strong>Workspace spawn cost is O(1)</strong> - the same
                  ~650ms whether your repo has 10 files or 10 million. No
                  cloning, no copying, no waiting.
                </p>
              </article>

              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Reboot-safe</h3>
                <p className="card-copy">
                  <strong>macOS unmounts shadow images</strong> on restart.
                  bayou resume automatically detects and remounts unmounted
                  shadows. bayou burn checks staged, unstaged, untracked,
                  stashes, unpushed commits, and open processes before deleting.
                </p>
              </article>

              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Deterministic ports &amp; env</h3>
                <p className="card-copy">
                  <strong>Each workspace gets predictable</strong> slot-based
                  ports. BAYOU_SLOT and BAYOU_PORT env vars plus .bayou.toml /
                  ~/.config/bayou/config.toml templating eliminate port
                  conflicts across parallel workspaces.
                </p>
              </article>

              <article className="guarantee-card reveal-card">
                <h3 className="card-title">Drop-in Claude Code hooks</h3>
                <p className="card-copy">
                  <strong>WorktreeCreate / WorktreeRemove hooks</strong> give
                  Claude Code native bayou workspace support. Add bayou hook
                  claude-create and claude-remove to .claude/settings.json and
                  coding agents get isolated workspaces automatically.
                </p>
              </article>
            </div>
          </section>

          <section className="section" aria-labelledby="ecosystem-heading">
            <div className="ecosystem-split">
              <div
                className="ecosystem-art"
                role="img"
                aria-label="Two luminous emerald and mint ribbons crossing in an X over a faint dark grid"
              >
                <EcosystemCanvas />
              </div>

              <div>
                <h2 id="ecosystem-heading" className="ecosystem-heading">
                  Ecosystem ready.
                  <br />
                  Zero learning curve.
                </h2>
                <p className="ecosystem-copy">
                  bayou is a thin wrapper around native macOS diskutil image +
                  standard Git internals. No FUSE daemons, no custom
                  filesystems, no kernel modules - just APFS copy-on-write doing
                  what it does best.
                </p>

                <div className="install-pill">
                  <span className="install-cmd">{installCommand}</span>
                  <svg
                    className="install-arrow"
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
                  <CopyInstallButton command={installCommand} />
                </div>

                <div className="ecosystem-chips">
                  <span className="chip">Rust CLI</span>
                  <span className="chip">Zero sudo</span>
                </div>
              </div>
            </div>
          </section>
        </main>

        <footer className="site-footer">
          <div className="footer-grid">
            <div className="footer-brand-col">
              <div className="footer-brand">
                <BayouMark
                  className="brand-mark"
                  primaryColor="#4d554d"
                  shadowColor="#161b16"
                />
                <span className="footer-wordmark">bayou.</span>
              </div>
              <p className="footer-sub">
                Fast, O(1) ephemeral workspaces.
                <br />
                Built for parallel agents.
              </p>
            </div>

            <nav className="footer-nav" aria-label="Footer">
              <Link href="/docs">Documentation</Link>
              <Link href="/docs/quick-start">Quick Start</Link>
              <Link href="/docs/cli">CLI Reference</Link>
            </nav>

            <div className="footer-right">
              <div className="footer-brand">
                <BayouMark
                  className="brand-mark"
                  primaryColor="#4d554d"
                  shadowColor="#161b16"
                />
                <span className="footer-wordmark">bayou.</span>
              </div>
              <div className="footer-built">
                <span>Built with</span>
                <svg
                  className="footer-heart"
                  viewBox="0 0 24 24"
                  fill="currentColor"
                  aria-label="love"
                >
                  <path d="M12 21.35l-1.45-1.32C5.4 15.36 2 12.28 2 8.5 2 5.42 4.42 3 7.5 3c1.74 0 3.41.81 4.5 2.09C13.09 3.81 14.76 3 16.5 3 19.58 3 22 5.42 22 8.5c0 3.78-3.4 6.86-8.55 11.54L12 21.35z" />
                </svg>
                <span>by binbandit</span>
              </div>
              <a
                href={githubRepoUrl}
                target="_blank"
                rel="noreferrer"
                className="github-pill"
              >
                GitHub
              </a>
            </div>
          </div>

          <div className="footer-legal">
            <span>© 2026 bayou. MIT License.</span>
            <span>Made for hackers by hackers.</span>
          </div>
        </footer>
      </div>
    </div>
  );
}
