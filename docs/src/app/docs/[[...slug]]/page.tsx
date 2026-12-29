import {
  DocsBody,
  DocsDescription,
  DocsPage,
  DocsTitle,
  MarkdownCopyButton,
  ViewOptionsPopover,
} from "fumadocs-ui/layouts/docs/page";
import { createRelativeLink } from "fumadocs-ui/mdx";
import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { AsciiScene } from "@/components/ascii-scene";
import { getMDXComponents } from "@/components/mdx";
import {
  getMarkdownPath,
  getPageImageUrl,
  gitConfig,
  withBasePath,
} from "@/lib/shared";
import { source } from "@/lib/source";

export default async function Page(props: PageProps<"/docs/[[...slug]]">) {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) notFound();

  const { body: MDX, toc } = await page.data.load();
  const markdownUrl = withBasePath(getMarkdownPath(page.url));
  // every page gets its own stretch of bayou in the header
  const seed = [...page.url].reduce(
    (h, c) => (h * 31 + c.charCodeAt(0)) % 997,
    7,
  );

  return (
    <DocsPage toc={toc} full={page.data.full}>
      <link rel="alternate" type="text/markdown" href={markdownUrl} />
      <div className="relative mb-2 h-36 overflow-hidden rounded-lg border bg-[#101616]">
        <AsciiScene
          scene="maze"
          seed={seed}
          cell={6}
          className="block size-full"
          label="ASCII art of bayou waterways winding through the marsh at night, seen from above"
        />
      </div>
      <DocsTitle className="font-normal tracking-[-0.04em] sm:text-4xl">
        {page.data.title}
      </DocsTitle>
      <DocsDescription className="mb-0">
        {page.data.description}
      </DocsDescription>
      <div className="flex flex-row gap-2 items-center border-b pb-6">
        <MarkdownCopyButton markdownUrl={markdownUrl} />
        <ViewOptionsPopover
          markdownUrl={markdownUrl}
          githubUrl={`https://github.com/${gitConfig.user}/${gitConfig.repo}/blob/${gitConfig.branch}/docs/content/docs/${encodeURI(page.path)}`}
        />
      </div>
      <DocsBody>
        <MDX
          components={getMDXComponents({
            a: createRelativeLink(source, page),
          })}
        />
      </DocsBody>
    </DocsPage>
  );
}

export async function generateStaticParams() {
  return source.generateParams();
}

export async function generateMetadata(
  props: PageProps<"/docs/[[...slug]]">,
): Promise<Metadata> {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) notFound();

  return {
    title: page.data.title,
    description: page.data.description,
    openGraph: {
      images: getPageImageUrl(page).url,
    },
  };
}
