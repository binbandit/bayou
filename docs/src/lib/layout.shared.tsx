import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { BayouMark } from "@/components/bayou-mark";
import { githubRepoUrl } from "@/lib/shared";

export function baseOptions(): BaseLayoutProps {
  return {
    nav: {
      title: (
        <span className="inline-flex items-center gap-1.5">
          <BayouMark
            className="size-6 shrink-0"
            primaryColor="#2FD4B0"
            shadowColor="#157F6B"
          />
          <span className="text-[21px] leading-none font-bold tracking-[-0.05em]">
            bayou
          </span>
        </span>
      ),
      url: "/",
    },
    githubUrl: githubRepoUrl,
  };
}
