# bayou docs

Documentation and landing page for [bayou](https://github.com/binbandit/bayou), built with Fumadocs and Next.js static export.

## Development

```bash
cd docs
bun install
bun run dev
```

Open `http://localhost:3000` for the landing page and `http://localhost:3000/docs` for the documentation.

## Static Build & Preview

```bash
bun run types:check
bun run lint
bun run build
bun run start
```

`bun run build` outputs a fully static site (including prebuilt Orama search index, OG images, and `llms.txt`) to `docs/out/`, ready for Vercel, Cloudflare Pages, Netlify, or GitHub Pages.
