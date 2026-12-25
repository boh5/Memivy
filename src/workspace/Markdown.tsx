import ReactMarkdown, { defaultUrlTransform, type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { remarkUnderline } from "./remarkUnderline";
import { Highlight } from "./components";
import { Children, cloneElement, createContext, isValidElement, memo, useContext, type ReactNode } from "react";
import "./markdown.css";
import type { Source } from "./api";
import { useTranslation } from "react-i18next";

const MEMIVY_WIKI_OR_RAW =
  /^memivy:\/\/(?:(wiki)\/(ext:[0-9a-f]{12}|[a-zA-Z0-9][a-zA-Z0-9_-]*)|(raw)\/([a-zA-Z0-9][a-zA-Z0-9_-]*))$/i;
const MEMIVY_LEGACY_SOURCE = /^memivy:\/\/source\/(capture|version)\/([0-9a-f-]{36})$/i;
const RELATIVE_MD = /^(?:\.\.?\/)+[^?#\s]+\.md(?:#[^#\s]*)?$/i;
const CONTROL_CHARS = /[\x00-\x1f\x7f]/;

/** Resolve a relative Markdown link inside a vault file while blocking escapes outside wiki/ or raw/. */
export function resolveVaultRelativeLink(
  currentPath: string,
  href: string,
): { kind: "wiki" | "raw"; relPath: string } | null {
  if (!href || !RELATIVE_MD.test(href)) return null;
  const cleanHref = href.split("#")[0];
  if (
    /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(cleanHref) ||
    cleanHref.startsWith("/") ||
    cleanHref.includes("\\") ||
    /%(?:2f|5c|00)/i.test(cleanHref)
  ) {
    return null;
  }
  const baseParts = currentPath.normalize("NFC").replace(/^\/+/, "").split("/").filter(Boolean);
  if (baseParts.length) baseParts.pop();
  const stack = [...baseParts];
  for (const rawSegment of cleanHref.split("/")) {
    if (!rawSegment) continue;
    if (rawSegment === ".") continue;
    if (rawSegment === "..") {
      if (!stack.length) return null;
      stack.pop();
      continue;
    }
    let decoded: string;
    try {
      decoded = decodeURIComponent(rawSegment).normalize("NFC");
    } catch {
      return null;
    }
    if (
      !decoded ||
      decoded === "." ||
      decoded === ".." ||
      decoded.startsWith(".") ||
      decoded.includes("/") ||
      decoded.includes("\\") ||
      CONTROL_CHARS.test(decoded)
    ) {
      return null;
    }
    stack.push(decoded);
  }
  if (!stack.length) return null;
  const relPath = stack.join("/");
  if (!relPath.toLowerCase().endsWith(".md")) return null;
  if (relPath.startsWith("wiki/_index/")) return null;
  if (relPath.startsWith("raw/")) return { kind: "raw", relPath };
  if (relPath.startsWith("wiki/")) return { kind: "wiki", relPath };
  return null;
}

// ReactMarkdown uses these functions as component types. Their identities must
// stay stable across parent renders, including changes to the highlight query.
const QueryContext = createContext("");
const LinkContext = createContext<{
  currentPath: string;
  sources: { source: Source; available: boolean }[];
  onSource?: (source: Source) => void;
  onNavigateLink?: (target: { kind: "wiki" | "raw"; relPath: string }) => void;
}>({ currentPath: "wiki/index.md", sources: [] });

function SourceLink({ children, href }: { children?: ReactNode; href?: string }) {
  const ctx = useContext(LinkContext);
  if (href) {
    const legacy = href.match(MEMIVY_LEGACY_SOURCE);
    if (legacy) {
      const source: Source = { kind: legacy[1] as "capture" | "version", id: legacy[2] };
      const available = ctx.sources.some(
        (c) => c.available && c.source.kind === source.kind && c.source.id === source.id,
      );
      return (
        <button
          className="markdown-citation"
          disabled={!available || !ctx.onSource}
          onClick={() => ctx.onSource?.(source)}
        >
          {children}
        </button>
      );
    }
    const stable = href.match(MEMIVY_WIKI_OR_RAW);
    if (stable) {
      const source: Source = stable[1]
        ? { kind: "wiki", id: stable[2] }
        : { kind: "raw", id: stable[4] };
      const listed = ctx.sources.find((c) => c.source.kind === source.kind && c.source.id === source.id);
      const available = listed ? listed.available : true;
      return (
        <button
          className="markdown-citation"
          disabled={!available || !ctx.onSource}
          onClick={() => ctx.onSource?.(source)}
        >
          {children}
        </button>
      );
    }
    const relative = resolveVaultRelativeLink(ctx.currentPath, href);
    if (relative) {
      return (
        <button
          className="markdown-citation markdown-vault-link"
          disabled={!ctx.onNavigateLink && !ctx.onSource}
          onClick={() => {
            if (ctx.onNavigateLink) ctx.onNavigateLink(relative);
            else if (ctx.onSource) {
              const stem = relative.relPath.split("/").pop()?.replace(/\.md$/i, "") || relative.relPath;
              ctx.onSource({ kind: relative.kind, id: stem, rel_path: relative.relPath });
            }
          }}
        >
          {children}
        </button>
      );
    }
  }
  return href && /^https?:\/\//i.test(href) ? (
    <a href={href} target="_blank" rel="noreferrer noopener">
      {children}
    </a>
  ) : (
    <span>{children}</span>
  );
}

export function urlTransform(url: string) {
  if (MEMIVY_WIKI_OR_RAW.test(url) || MEMIVY_LEGACY_SOURCE.test(url)) return url;
  if (RELATIVE_MD.test(url)) return url;
  if (/^memivy:/i.test(url)) return "";
  return defaultUrlTransform(url);
}

function ImagePlaceholder({ alt }: { alt?: string }) {
  const { t } = useTranslation("editor");
  return <span className="markdown-image">{t("image", { alt: alt || t("imageLink") })}</span>;
}

function Highlighted({ children }: { children: ReactNode }) {
  const query = useContext(QueryContext);
  function highlight(nodes: ReactNode): ReactNode {
    return Children.map(nodes, (child) =>
      typeof child === "string" ? (
        <Highlight text={child} query={query} />
      ) : isValidElement<{ children?: ReactNode }>(child) ? (
        cloneElement(child, {}, highlight(child.props.children))
      ) : (
        child
      ),
    );
  }
  return <>{highlight(children)}</>;
}

const components: Components = {
  p: ({ children }) => (
    <p>
      <Highlighted>{children}</Highlighted>
    </p>
  ),
  li: ({ children, className }) => (
    <li className={className}>
      <Highlighted>{children}</Highlighted>
    </li>
  ),
  h1: ({ children }) => (
    <h1>
      <Highlighted>{children}</Highlighted>
    </h1>
  ),
  h2: ({ children }) => (
    <h2>
      <Highlighted>{children}</Highlighted>
    </h2>
  ),
  h3: ({ children }) => (
    <h3>
      <Highlighted>{children}</Highlighted>
    </h3>
  ),
  a: SourceLink,
  img: ImagePlaceholder,
  table: ({ children }) => (
    <div className="markdown-table-scroll">
      <table>{children}</table>
    </div>
  ),
};

const plugins = [remarkGfm, remarkUnderline];

export default memo(function Markdown({
  text,
  query = "",
  currentPath = "wiki/page.md",
  sources = [],
  onSource,
  onNavigateLink,
}: {
  text: string;
  query?: string;
  currentPath?: string;
  sources?: { source: Source; available: boolean }[];
  onSource?: (source: Source) => void;
  onNavigateLink?: (target: { kind: "wiki" | "raw"; relPath: string }) => void;
}) {
  return (
    <QueryContext value={query}>
      <LinkContext value={{ currentPath, sources, onSource, onNavigateLink }}>
        <div className="markdown-prose">
          <ReactMarkdown remarkPlugins={plugins} skipHtml components={components} urlTransform={urlTransform}>
            {text}
          </ReactMarkdown>
        </div>
      </LinkContext>
    </QueryContext>
  );
});
