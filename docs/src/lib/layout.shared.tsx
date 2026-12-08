import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { BayouMark } from "@/components/bayou-mark";
import { githubRepoUrl } from "@/lib/shared";

export function baseOptions(): BaseLayoutProps {
  return {
    nav: {
      title: (
        <span className="inline-flex items-center gap-2">
          <BayouMark
            className="size-5 shrink-0"
            primaryColor="currentColor"
            shadowColor="#2f8f4f"
          />
          <span className="text-[19px] leading-none font-semibold tracking-[-0.03em]">
            bayou<span className="text-[#3e9d55]">.</span>
          </span>
        </span>
      ),
      url: "/",
    },
    githubUrl: githubRepoUrl,
  };
}
