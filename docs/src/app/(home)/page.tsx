import Link from "next/link";
import { AsciiScene } from "@/components/ascii-scene";
import { BayouMark } from "@/components/bayou-mark";
import { Faq } from "@/components/landing/faq";
import { InView } from "@/components/landing/in-view";
import { QuickStart } from "@/components/landing/quick-start";
import { githubRepoUrl } from "@/lib/shared";

const reasons = [
  "Instant workspace creation - no cloning, no waiting",
  "Warm from the start - node_modules, build caches and .env live in the base image",
  "Isolated .git per workspace - shared objects via alternates, no git worktree rot",
  "Zero-downtime bayou sync - stacked shadow layers refresh the base under live workspaces",
  "Reboot-safe - bayou resume remounts, bayou burn never drops unsaved work",
  "Drop-in Claude Code hooks - WorktreeCreate / WorktreeRemove",
];

/** Milliseconds to create a worktree of pulumi/docs and run `git status` in it (/docs/benchmarks). */
const worktreeTimes = [
  { tool: "git worktree", ms: 3581 },
  { tool: "twig", ms: 2723 },
  { tool: "sap", ms: 692 },
  { tool: "sap, prewarmed", ms: 105 },
  { tool: "bayou", ms: 63 },
];
const slowestWorktree = Math.max(...worktreeTimes.map((t) => t.ms));

function Check() {
  return (
    <span className="check-circle">
      <svg
        aria-hidden="true"
        width="11"
        height="11"
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="2.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      >
        <polyline points="5 12 10 17 19 7" />
      </svg>
    </span>
  );
}

export default function HomePage() {
  return (
    <div className="landing">
      {/* ================= HEADER + HERO ================= */}
      <div className="hero-band">
        <AsciiScene
          scene="night"
          className="hero-scene"
          label="ASCII art of a bayou at night: a moon rising behind bald cypress draped in Spanish moss, mist on black water, fireflies blinking"
        />

        <header className="site-header">
          <Link href="/" className="brand-link" aria-label="bayou home">
            <BayouMark
              className="brand-mark"
              primaryColor="#2FD4B0"
              shadowColor="#157F6B"
            />
            <span className="brand-wordmark">bayou</span>
          </Link>

          <nav className="site-nav" aria-label="Primary navigation">
            <Link href="/docs" className="nav-link">
              <svg
                className="nav-icon"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.75"
                strokeLinecap="round"
                strokeLinejoin="round"
                aria-hidden="true"
              >
                <path d="M4 5.5A2.5 2.5 0 0 1 6.5 3H20v17H6.5A2.5 2.5 0 0 1 4 17.5z" />
                <path d="M4 17.5A2.5 2.5 0 0 1 6.5 15H20" />
              </svg>
              <span>Docs</span>
            </Link>
            <Link href="/docs/quick-start" className="nav-link">
              <svg
                className="nav-icon"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.75"
                strokeLinecap="round"
                strokeLinejoin="round"
                aria-hidden="true"
              >
                <circle cx="12" cy="12" r="9" />
                <line x1="12" y1="8" x2="12" y2="16" />
                <polyline points="8.5 12.5 12 16 15.5 12.5" />
              </svg>
              <span>Quick Start</span>
            </Link>
            <Link href="/docs/cli" className="nav-link">
              CLI Reference
            </Link>
            <a
              href={githubRepoUrl}
              target="_blank"
              rel="noopener noreferrer"
              className="nav-link"
            >
              GitHub
            </a>
          </nav>
        </header>

        <section className="hero" aria-label="Introduction">
          <h1 className="hero-headline">
            <span className="headline-mask">
              <span className="headline-line line-1">Instant workspaces.</span>
            </span>
            <span className="headline-mask">
              <span className="headline-line line-2">
                Built for <span className="teal-accent">parallel agents.</span>
              </span>
            </span>
          </h1>

          <div className="hero-fade-group">
            <p className="hero-description">
              Ephemeral workspaces powered by Copy-on-Write overlays. Spin up
              isolated environments in milliseconds, not minutes.
            </p>

            <div className="hero-actions">
              <Link href="/docs/quick-start" className="btn btn-primary">
                Get Started
              </Link>
              <a
                href={githubRepoUrl}
                target="_blank"
                rel="noopener noreferrer"
                className="btn btn-secondary"
              >
                View on GitHub
              </a>
            </div>
          </div>
        </section>
      </div>

      {/* ================= STATS BAR ================= */}
      <InView
        as="section"
        className="stats-bar"
        aria-label="Performance metrics"
      >
        <div className="stats-rule" aria-hidden="true" />
        <div className="container">
          <div className="stats-grid">
            <div className="stat-cell">
              <div className="stat-label">workspace spawn</div>
              <div className="stat-figure">
                ~30<span className="stat-unit">ms</span>
              </div>
              <div className="stat-subtitle">
                with a spare ready, 0.3-0.5s without
              </div>
            </div>
            <div className="stat-cell">
              <div className="stat-label">vs git worktree, 14,811 files</div>
              <div className="stat-figure">
                57<span className="stat-unit">x faster</span>
              </div>
              <div className="stat-subtitle">63ms vs 3.58s</div>
            </div>
            <div className="stat-cell">
              <div className="stat-label">writes in a fresh workspace</div>
              <div className="stat-figure">
                ~1.6<span className="stat-unit">GB/s</span>
              </div>
              <div className="stat-subtitle">
                native APFS, no FUSE/NFS, zero sudo
              </div>
            </div>
          </div>
        </div>
      </InView>

      {/* ================= FIRST ASCII BAND ================= */}
      <div className="wave-band">
        <AsciiScene
          scene="fork"
          cell={6}
          className="band-scene"
          label="ASCII art of a moonlit bayou channel seen from above, forking into four"
        />
      </div>

      {/* ================= WHY BAYOU ================= */}
      <section className="why-section" id="why-bayou">
        <div className="container">
          <div className="why-grid">
            <div>
              <h2 className="section-title">
                Why bayou?
                <span className="section-subtitle">A new way to work.</span>
              </h2>
            </div>

            <ul className="checklist">
              {reasons.map((reason) => (
                <li key={reason} className="checklist-item">
                  <Check />
                  <span>{reason}</span>
                </li>
              ))}
            </ul>
          </div>
        </div>
      </section>

      {/* ================= BUILT FOR AI AGENTS ================= */}
      <section className="agents-section" id="agents">
        <div className="container">
          <h2 className="section-title">
            Built for AI agents.
            <span className="section-subtitle">
              And for humans who use them.
            </span>
          </h2>

          <InView
            className="tree-diagram"
            role="img"
            aria-label="Workspace copy-on-write tree diagram branching from bayou base to parallel agent branches"
          >
            <div className="tree-root tree-node" data-step="0">
              <BayouMark
                className="tree-mark"
                primaryColor="#2FD4B0"
                shadowColor="#157F6B"
              />
              <span className="tree-root-label">bayou</span>
            </div>

            <pre className="btree-ascii" aria-hidden="true">
              <span className="btree-tier" data-step="1">
                {"           │\n     ┌─────┴─────┐\n     │           │"}
              </span>
              <span className="btree-tier" data-step="2">
                {"  ┌──┴──┐     ┌──┴──┐\n  │     │     │     │"}
              </span>
              <span className="btree-tier" data-step="3">
                {"┌─┴─┐ ┌─┴─┐ ┌─┴─┐ ┌─┴─┐\n│   │ │   │ │   │ │   │"}
              </span>
            </pre>

            <div className="tree-base-wrap">
              <div className="tree-base-line" data-step="4" />
              <span className="tree-base-label tree-node" data-step="4">
                base
              </span>
            </div>

            <div className="tree-branches">
              {["branch / agent", "branch / agent", "branch"].map(
                (label, i) => (
                  // biome-ignore lint/suspicious/noArrayIndexKey: the labels repeat and never reorder
                  <div key={i} className="tree-branch-col">
                    <span className="tree-branch-label tree-node" data-step="5">
                      {label}
                    </span>
                    <div className="tree-stem" data-step="5" />
                  </div>
                ),
              )}
            </div>
          </InView>
        </div>
      </section>

      {/* ================= BENCHMARKS ================= */}
      <InView as="section" className="benchmarks-section" id="benchmarks">
        <div className="container">
          <div className="benchmarks-grid">
            <div>
              <h2 className="section-title">
                Benchmarks.
                <span className="section-subtitle">
                  Real numbers, not vibes.
                </span>
              </h2>
              <p className="benchmarks-intro">
                Measured on an M4 Max. With a spare ready, bayou creates a
                workspace in 0.02 to 0.04s, whether the repo has 10 files or a
                million. git worktree checks out every file, which takes 72s at
                a million. Creating and removing a worktree of the repo below
                uses 2.1s of CPU time with bayou, 4.3 to 4.8s with sap and 6.8s
                with git.
              </p>
            </div>

            <div>
              <div className="charts-stack">
                <div className="chart-card">
                  <h3 className="chart-title">
                    New worktree of a 14,811-file repo
                  </h3>
                  <ul className="bar-chart">
                    {worktreeTimes.map(({ tool, ms }) => (
                      <li
                        key={tool}
                        className={
                          tool === "bayou" ? "bar-row bayou-row" : "bar-row"
                        }
                      >
                        <span className="bar-tool">{tool}</span>
                        <span className="bar-track">
                          <span
                            className="bar-fill"
                            style={{
                              width: `${(ms / slowestWorktree) * 100}%`,
                            }}
                          />
                        </span>
                        <span className="bar-time">
                          {ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(2)}s`}
                        </span>
                      </li>
                    ))}
                  </ul>
                  <p className="chart-note">
                    Pulumi's docs, up to the end of the first git status. bayou
                    prepares spare workspaces by default, and sap does if you
                    ask it to. With no spare ready, bayou takes 359ms.
                  </p>
                </div>

                <div className="chart-card">
                  <h3 className="chart-title">Spawn time as the repo grows</h3>
                  <svg
                    className="line-chart-svg"
                    viewBox="0 0 440 150"
                    role="img"
                    aria-label="Line chart, log scales: git worktree add climbs from 0.02s at 10 files to 71.6s at a million, while bayou new stays between 0.02s and 0.04s"
                  >
                    <g stroke="#3b4341" strokeWidth="1">
                      <line x1="40" y1="15" x2="390" y2="15" />
                      <line x1="40" y1="45" x2="390" y2="45" />
                      <line x1="40" y1="75" x2="390" y2="75" />
                      <line x1="40" y1="105" x2="390" y2="105" />
                      <line x1="40" y1="135" x2="390" y2="135" />
                    </g>
                    <g
                      fill="#454c49"
                      fontFamily="var(--font-mono)"
                      fontSize="11"
                    >
                      <text x="40" y="152">
                        10 files
                      </text>
                      <text x="390" y="152" textAnchor="end">
                        1M files
                      </text>
                    </g>
                    <g
                      fill="#454c49"
                      fontFamily="var(--font-mono)"
                      fontSize="11"
                      textAnchor="end"
                    >
                      <text x="34" y="19">
                        100s
                      </text>
                      <text x="34" y="49">
                        10s
                      </text>
                      <text x="34" y="79">
                        1s
                      </text>
                      <text x="34" y="109">
                        0.1s
                      </text>
                      <text x="34" y="139">
                        10ms
                      </text>
                    </g>
                    <path
                      className="chart-curve"
                      stroke="#394642"
                      d="M 40 127.2 L 180 105.7 L 250 79.9 L 320 50.6 L 390 19.4"
                    />
                    <path
                      className="chart-curve"
                      stroke="#58b79f"
                      d="M 40 121.0 L 180 124.4 L 250 126.1 L 320 119.9 L 390 117.7"
                    />
                    <g className="chart-dots" fill="#394642">
                      <circle cx="40" cy="127.2" r="2.5" />
                      <circle cx="180" cy="105.7" r="2.5" />
                      <circle cx="250" cy="79.9" r="2.5" />
                      <circle cx="320" cy="50.6" r="2.5" />
                      <circle cx="390" cy="19.4" r="2.5" />
                    </g>
                    <g className="chart-dots" fill="#58b79f">
                      <circle cx="40" cy="121.0" r="2.5" />
                      <circle cx="180" cy="124.4" r="2.5" />
                      <circle cx="250" cy="126.1" r="2.5" />
                      <circle cx="320" cy="119.9" r="2.5" />
                      <circle cx="390" cy="117.7" r="2.5" />
                    </g>
                    <text
                      x="398"
                      y="24"
                      fill="#65726e"
                      fontFamily="var(--font-mono)"
                      fontSize="12"
                    >
                      git
                    </text>
                    <text
                      x="398"
                      y="122"
                      fill="#58b79f"
                      fontFamily="var(--font-mono)"
                      fontSize="12"
                    >
                      bayou
                    </text>
                  </svg>
                </div>
              </div>

              <div className="benchmarks-more">
                <span className="vs-label">VS</span>
                <Link href="/docs/benchmarks" className="more-link">
                  Full benchmarks
                </Link>
              </div>
            </div>
          </div>
        </div>
      </InView>

      {/* ================= QUICK START ================= */}
      <section className="quickstart-section" id="quick-start">
        <div className="container">
          <QuickStart />
        </div>
      </section>

      {/* ================= FAQ ================= */}
      <section className="faq-section" id="faq">
        <div className="container">
          <div className="faq-grid">
            <div>
              <h2 className="section-title">
                FAQ.
                <span className="section-subtitle">Quick answers</span>
              </h2>
            </div>
            <Faq />
          </div>
        </div>
      </section>

      {/* ================= FOOTER ================= */}
      <footer className="site-footer">
        <div className="container">
          <div className="footer-inner">
            <div>
              <Link href="/" className="footer-brand" aria-label="bayou home">
                <BayouMark
                  className="footer-mark"
                  primaryColor="#2FD4B0"
                  shadowColor="#157F6B"
                />
                <span className="footer-wordmark">bayou</span>
              </Link>
            </div>

            <div className="footer-right">
              <div className="footer-links-grid">
                <div>
                  <h3 className="footer-col-heading">Get Started</h3>
                  <ul className="footer-col-list">
                    <li>
                      <Link href="/docs">Docs</Link>
                    </li>
                    <li>
                      <Link href="/docs/quick-start">Quick Start</Link>
                    </li>
                    <li>
                      <Link href="/docs/cli">CLI Reference</Link>
                    </li>
                  </ul>
                </div>
                <div>
                  <h3 className="footer-col-heading">Resources</h3>
                  <ul className="footer-col-list">
                    <li>
                      <a
                        href={githubRepoUrl}
                        target="_blank"
                        rel="noopener noreferrer"
                      >
                        GitHub
                      </a>
                    </li>
                    <li>
                      <Link href="/docs/architecture">Architecture</Link>
                    </li>
                    <li>
                      <Link href="/docs/benchmarks">Benchmarks</Link>
                    </li>
                  </ul>
                </div>
              </div>

              <a
                href={githubRepoUrl}
                target="_blank"
                rel="noopener noreferrer"
                className="footer-badge"
              >
                <svg
                  width="16"
                  height="16"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.75"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  aria-hidden="true"
                >
                  <rect x="3" y="3" width="18" height="18" rx="4" />
                  <path d="M9 17c0-2 1-3 3-3s3 1 3 3" />
                  <circle cx="12" cy="10" r="2.2" />
                </svg>
                <span>MIT License · Rust · macOS 26+</span>
              </a>

              <p className="footer-copyright">© 2026 bayou.</p>
            </div>
          </div>
        </div>

        {/* ================= CLOSING ASCII BAND ================= */}
        <div className="wave-band">
          <AsciiScene
            scene="maze"
            cell={6}
            className="band-scene"
            label="ASCII art of bayou waterways winding through the marsh at night, seen from above"
          />
        </div>
      </footer>
    </div>
  );
}
