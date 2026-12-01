export interface DocPage {
  slug: string;
  heading: string;
  name: string;
  description: string;
  source?: string;
}

export const docPages: DocPage[] = [
  {
    slug: "getting-started",
    heading: "Getting started",
    name: "Getting started",
    description: "Get a Linux host, install Spawnbox, check KVM and create your first sandbox, step by step.",
  },
  {
    slug: "cli",
    heading: "Use the CLI",
    name: "CLI",
    description: "Use the spawnbox command for sandboxes, commands, terminals, files, templates, volumes and secrets.",
  },
  {
    slug: "guides",
    heading: "How to use Spawnbox",
    name: "Guides",
    description:
      "Run commands, build templates, use the coding agent templates, keep secrets outside the sandbox, control network access, fork, pause and more.",
  },
  {
    slug: "fleet",
    heading: "Use more than one host",
    name: "Fleets",
    description: "Run Spawnbox on more than one host: a primary, workers and edges, failover, draining and autoscaling.",
    source: "docs/multi-host.md",
  },
  {
    slug: "api",
    heading: "API reference",
    name: "API reference",
    description: "Every HTTP endpoint for sandboxes, commands, files, templates, services, secrets, volumes, tenants, events and nodes.",
    source: "docs/api-reference.md",
  },
  {
    slug: "configuration",
    heading: "Configuration",
    name: "Configuration",
    description: "Change the server settings in /etc/spawnbox/spawnbox.env: the flags of spawn-api serve and their defaults.",
    source: "docs/configuration.md",
  },
  {
    slug: "troubleshooting",
    heading: "Troubleshooting",
    name: "Troubleshooting",
    description: "Common problems, their causes and what to do: KVM, host capacity, keys, quotas and template builds.",
    source: "docs/configuration.md",
  },
  {
    slug: "architecture",
    heading: "How Spawnbox works",
    name: "How it works",
    description: "How a sandbox runs: a Firecracker microVM restored from a template snapshot, an agent over vsock, and one egress proxy for network rules and secrets.",
  },
  {
    slug: "development",
    heading: "Development",
    name: "Development",
    description: "Build Spawnbox from source, run its tests with real VMs, and find your way around the repository.",
  },
];

export function docSource(page: DocPage): string {
  return page.source ?? "README.md";
}

export function docSourceFiles(): string[] {
  return [...new Set([...docPages.map(docSource), "docs/backup-restore.md"])];
}

export const repoUrl = "https://github.com/TulipFarm/spawnbox";
const fence = /^\s*(```|~~~)/;

/** GitHub's heading anchor: lower case, punctuation removed, spaces as hyphens. */
export function slugify(text: string): string {
  return text
    .replace(/`/g, "")
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s/g, "-");
}

interface Section {
  source: string;
  heading: string;
  body: string[];
  anchors: Map<string, string>;
}

function parseFileSections(source: string, markdown: string): Section[] {
  const lines = markdown.split("\n");
  const sections: Section[] = [];
  const counts = new Map<string, number>();
  const unique = (seen: Map<string, number>, text: string) => {
    const base = slugify(text);
    const n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    return n ? `${base}-${n}` : base;
  };
  let current: Section | undefined;
  let local = new Map<string, number>();
  let inFence = false;
  for (const line of lines) {
    if (fence.test(line)) inFence = !inFence;
    const h = inFence ? null : /^(#{1,6}) (.+)$/.exec(line);
    if (h && h[1] === "##") {
      current = { source, heading: h[2], body: [], anchors: new Map() };
      local = new Map();
      sections.push(current);
      current.anchors.set(unique(counts, h[2]), "");
      continue;
    }
    if (h) {
      const global = unique(counts, h[2]);
      if (current && h[1].length > 2) current.anchors.set(global, unique(local, h[2]));
    }
    current?.body.push(line);
  }
  return sections;
}

function resolveRepoPath(fromSource: string, relativePath: string): string {
  const baseParts = fromSource.split("/").slice(0, -1);
  for (const part of relativePath.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") baseParts.pop();
    else baseParts.push(part);
  }
  return baseParts.join("/");
}

export function docSections(files: Map<string, string>): Map<string, string> {
  const sections: Section[] = [];
  for (const [source, markdown] of files) {
    sections.push(...parseFileSections(source, markdown));
  }

  const anchorBySource = new Map<string, [string | undefined, string]>();
  const globalAnchorPage = new Map<string, [string | undefined, string, string]>();
  const fileDefaultSlug = new Map<string, string>();
  for (const s of sections) {
    const page = docPages.find((p) => p.heading === s.heading && docSource(p) === s.source);
    if (page && !fileDefaultSlug.has(s.source)) fileDefaultSlug.set(s.source, page.slug);
    for (const [global, own] of s.anchors) {
      anchorBySource.set(`${s.source}#${global}`, [page?.slug, own]);
      if (!globalAnchorPage.has(global) || page) {
        globalAnchorPage.set(global, [page?.slug, own, s.source]);
      }
    }
  }

  const link = (fromSource: string, target: string) => {
    if (/^[a-z]+:/i.test(target)) return target;
    if (target.startsWith("#")) {
      const anchor = target.slice(1);
      const localFound = anchorBySource.get(`${fromSource}#${anchor}`);
      if (localFound) {
        const [slug, own] = localFound;
        if (!slug) {
          return fromSource === "README.md" ? `${repoUrl}${target}` : `${repoUrl}/blob/main/${fromSource}${target}`;
        }
        return `/docs/${slug}/${own ? `#${own}` : ""}`;
      }
      const globalFound = globalAnchorPage.get(anchor);
      if (globalFound) {
        const [slug, own, src] = globalFound;
        if (!slug) {
          return src === "README.md" ? `${repoUrl}${target}` : `${repoUrl}/blob/main/${src}${target}`;
        }
        return `/docs/${slug}/${own ? `#${own}` : ""}`;
      }
      throw new Error(`${fromSource} link to a missing heading: ${target}`);
    }
    const hashIdx = target.indexOf("#");
    const rawPath = hashIdx === -1 ? target : target.slice(0, hashIdx);
    const anchor = hashIdx === -1 ? "" : target.slice(hashIdx + 1);
    const repoPath = resolveRepoPath(fromSource, rawPath);
    if (anchor) {
      const found = anchorBySource.get(`${repoPath}#${anchor}`);
      if (found && found[0]) {
        return `/docs/${found[0]}/${found[1] ? `#${found[1]}` : ""}`;
      }
    } else {
      const defaultSlug = fileDefaultSlug.get(repoPath);
      if (defaultSlug) return `/docs/${defaultSlug}/`;
    }
    return `${repoUrl}/blob/main/${repoPath}${anchor ? `#${anchor}` : ""}`;
  };

  const out = new Map<string, string>();
  for (const page of docPages) {
    const src = docSource(page);
    const s = sections.find((x) => x.heading === page.heading && x.source === src);
    if (!s) throw new Error(`${src} has no "## ${page.heading}" section`);
    let inBodyFence = false;
    const body = s.body.map((line) => {
      if (fence.test(line)) {
        inBodyFence = !inBodyFence;
        return line;
      }
      if (inBodyFence) return line;
      const demoted = line.replace(/^#(#{2,6}) /, "$1 ");
      return demoted.replace(/\]\(([^)\s]+)\)/g, (_, t: string) => `](${link(src, t)})`);
    });
    out.set(page.slug, body.join("\n").trim());
  }
  return out;
}

