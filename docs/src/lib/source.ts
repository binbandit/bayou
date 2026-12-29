import { llms, loader } from "fumadocs-core/source";
import { metaSchema, pageSchema } from "fumadocs-core/source/schema";
import { applyMdxPreset } from "fumadocs-mdx/config";
import { defineDocs } from "fumadocs-mdx/macro";
import { docsRoute, getMarkdownPath, siteUrl } from "./shared";

const docs = defineDocs({
  dir: "content/docs",
  docs: {
    schema: pageSchema,
    // code takes the site's teal greens instead of GitHub's purple and blue
    mdxOptions: applyMdxPreset({
      rehypeCodeOptions: {
        themes: { light: "vitesse-light", dark: "poimandres" },
      },
    }),
  },
  meta: {
    schema: metaSchema,
  },
});

export const source = loader({
  baseUrl: docsRoute,
  source: docs.toFumadocsSource(),
  plugins: [],
});

function markdownUrl(url: string) {
  return `${siteUrl}${getMarkdownPath(url)}`;
}

export const docsLlms = llms(source, {
  renderUrl: ({ url }) => (url.startsWith("/") ? markdownUrl(url) : url),
  renderPage: async (page) => {
    const text = await page.data.getText("processed");
    // Fumadocs preserves both Markdown links and MDX card hrefs as authored.
    const body = text.replace(
      /(?<=\]\(|href=")\/docs(?:\/[\w-]+)*(?=[#?)"])/g,
      markdownUrl,
    );
    return `# ${page.data.title} (${siteUrl}${page.url})\n\n${body}`;
  },
});
