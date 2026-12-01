import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { defineCollection } from "astro:content";
import type { LoaderContext } from "astro/loaders";
import { docPages, docSections, docSourceFiles } from "./data/docs";

const repoRoot = new URL("../../", import.meta.url);
const sourcePaths = docSourceFiles().map((rel) => [rel, fileURLToPath(new URL(rel, repoRoot))] as const);

async function sync({ store, renderMarkdown, generateDigest }: LoaderContext) {
  const files = new Map<string, string>(
    await Promise.all(sourcePaths.map(async ([rel, abs]) => [rel, await readFile(abs, "utf8")] as const)),
  );
  const sections = docSections(files);
  const pages = await Promise.all(
    docPages.map(async (page) => {
      const body = sections.get(page.slug)!;
      return { page, body, rendered: await renderMarkdown(body) };
    }),
  );
  const ids = new Map(pages.map((p) => [p.page.slug, new Set(p.rendered.metadata?.headings?.map((h) => h.slug))]));
  for (const { page, body } of pages) {
    for (const [, slug, anchor] of body.matchAll(/\]\(\/docs\/([^/]+)\/#([^)]+)\)/g)) {
      if (!ids.get(slug)?.has(anchor)) throw new Error(`/docs/${page.slug}/ links to a missing heading: /docs/${slug}/#${anchor}`);
    }
  }
  store.clear();
  for (const { page, body, rendered } of pages) {
    store.set({ id: page.slug, data: {}, body, rendered, digest: generateDigest(body) });
  }
}

const watched = new Set(sourcePaths.map(([, abs]) => abs));

const docs = defineCollection({
  loader: {
    name: "readme-docs",
    load: async (context) => {
      await sync(context);
      for (const abs of watched) context.watcher?.add(abs);
      context.watcher?.on("change", (path) => {
        if (watched.has(path)) void sync(context);
      });
    },
  },
});

export const collections = { docs };
