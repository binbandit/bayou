import { createGetUrl } from "fumadocs-core/source";

export const appName = "bayou";
export const docsRoute = "/docs";
export const docsImageRoute = "/og/docs";

export const gitConfig = {
  user: "binbandit",
  repo: "bayou",
  branch: "main",
} as const;

export const githubRepoUrl = `https://github.com/${gitConfig.user}/${gitConfig.repo}`;
export const installCommand = `cargo install --git ${githubRepoUrl}`;

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, "image.png"];

  return { segments, url: getImageUrl(segments, page.locale) };
}
