import { llms, loader } from "fumadocs-core/source";
import { metaSchema, pageSchema } from "fumadocs-core/source/schema";
import { applyMdxPreset } from "fumadocs-mdx/config";
import { defineDocs } from "fumadocs-mdx/macro";
import { docsRoute, withBasePath } from "./shared";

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

export const docsLlms = llms(source, {
  renderPage: async (page) => `# ${page.data.title} (${withBasePath(page.url)})

${await page.data.getText("processed")}`,
  renderUrl: (item) =>
    withBasePath(
      /^\/.*\.(md|txt)$/.test(item.url) ? `/llms.mdx${item.url}` : item.url,
    ),
});
