import type { Metadata } from "next";
import { Inter, JetBrains_Mono } from "next/font/google";
import { Provider } from "@/components/provider";
import { withBasePath } from "@/lib/shared";
import "./global.css";

const inter = Inter({
  subsets: ["latin"],
  variable: "--font-inter",
});

const jetbrainsMono = JetBrains_Mono({
  subsets: ["latin"],
  variable: "--font-jetbrains-mono",
});

export const metadata: Metadata = {
  metadataBase: new URL(
    process.env.NEXT_PUBLIC_SITE_URL ?? "https://binbandit.github.io/bayou",
  ),
  title: {
    default: "bayou - Ephemeral workspaces for parallel agents",
    template: "%s - bayou",
  },
  description:
    "Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents on macOS 26+.",
  openGraph: {
    title: "bayou - Ephemeral workspaces for parallel agents",
    description:
      "Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents on macOS 26+.",
    siteName: "bayou",
    type: "website",
  },
};

export default function Layout({ children }: LayoutProps<"/">) {
  return (
    <html
      lang="en"
      className={`${inter.variable} ${jetbrainsMono.variable} dark`}
      suppressHydrationWarning
    >
      <head>
        <link rel="describedby" href={withBasePath("/llms.txt")} />
      </head>
      <body className="flex flex-col min-h-screen font-sans antialiased">
        <Provider>{children}</Provider>
      </body>
    </html>
  );
}
