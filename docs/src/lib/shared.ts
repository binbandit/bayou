import { createGetUrl } from "fumadocs-core/source";

export const appName = "bayou";
export const docsRoute = "/docs";
export const docsImageRoute = "/og/docs";
export const basePath = (process.env.NEXT_PUBLIC_BASE_PATH ?? "").replace(
  /\/$/,
  "",
);
export const siteUrl =
  process.env.NEXT_PUBLIC_SITE_URL?.replace(/\/$/, "") ?? basePath;

export const gitConfig = {
  user: "binbandit",
  repo: "bayou",
  branch: "main",
} as const;

export const githubRepoUrl = `https://github.com/${gitConfig.user}/${gitConfig.repo}`;
export const installCommand = `cargo install --git ${githubRepoUrl}`;

export function withBasePath(path: string) {
  if (!basePath) return path;
  return `${basePath}${path.startsWith("/") ? path : `/${path}`}`;
}

export function getMarkdownPath(url: string) {
  // Fumadocs passes page URLs to indexNode and file paths to serve.
  const file = /\.(md|txt)$/.test(url) ? url : `${url}.md`;
  return `/llms.mdx${file}`;
}

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, "image.png"];

  return { segments, url: getImageUrl(segments, page.locale) };
}
