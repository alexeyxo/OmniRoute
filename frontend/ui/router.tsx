import { createContext, forwardRef, useContext } from "react";

export type Route = {
  pathname: string;
  params: Record<string, string>;
  search: URLSearchParams;
};
export const RouteContext = createContext<Route | null>(null);
export function usePathname() {
  return useContext(RouteContext)!.pathname;
}
export function useParams() {
  return useContext(RouteContext)!.params;
}
export function useSearchParams() {
  return useContext(RouteContext)!.search;
}

type Options = { scroll?: boolean; confirmed?: boolean };
export type Mode = "push" | "replace" | "pop" | "refresh";
type Visit = (url: URL, mode: Mode, scroll: boolean, confirmed?: boolean) => void;
let visit: Visit | undefined;
let preload: ((url: URL) => void) | undefined;

export function dashboardPath(path: string) {
  return (
    (path === "/dashboard" || path.startsWith("/dashboard/")) &&
    path.replace(/\/$/, "") !== "/dashboard/onboarding"
  );
}

function internal(url: URL) {
  return url.origin === location.origin && dashboardPath(url.pathname);
}

function navigate(path: string, replace: boolean, options?: Options) {
  const url = new URL(path, location.href);
  if (url.protocol !== "http:" && url.protocol !== "https:") return;
  if (visit && internal(url)) {
    visit(url, replace ? "replace" : "push", options?.scroll !== false, options?.confirmed);
  } else if (url.href !== location.href) {
    if (replace) location.replace(url);
    else location.assign(url);
  }
}

const router = {
  push: (path: string, options?: Options) => navigate(path, false, options),
  replace: (path: string, options?: Options) => navigate(path, true, options),
  refresh: () => visit?.(new URL(location.href), "refresh", false),
  back: () => history.back(),
  forward: () => history.forward(),
  prefetch(path: string) {
    const url = new URL(path, location.href);
    if (internal(url) && url.pathname !== location.pathname) preload?.(url);
  },
};
export function useRouter() {
  return router;
}

// Delegate after React handlers so custom actions and unsaved-edit dialogs can cancel a click.
// This also covers plain anchors and links in mobile portals outside the root element.
export function installNavigation(onVisit: Visit, onPrefetch: (url: URL) => void) {
  visit = onVisit;
  preload = onPrefetch;
  window.addEventListener("popstate", () => onVisit(new URL(location.href), "pop", false));
  document.addEventListener("click", (event) => {
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      !(event.target instanceof Element)
    )
      return;
    const link = event.target.closest<HTMLAnchorElement>("a[href]");
    if (
      !(link instanceof HTMLAnchorElement) ||
      link.hasAttribute("download") ||
      (link.target && link.target !== "_self") ||
      link.relList.contains("external") ||
      link.getAttribute("href")?.startsWith("#")
    )
      return;
    const url = new URL(link.href);
    if (!internal(url)) return;
    if (url.pathname === location.pathname && url.search === location.search && url.hash) return;
    event.preventDefault();
    navigate(url.href, link.hasAttribute("data-replace"), {
      scroll: !link.hasAttribute("data-no-scroll"),
    });
  });
}

export function matchPage<T>(path: string, pages: Record<string, () => Promise<T>>) {
  const prefix = "../src/app/(dashboard)";
  const exact = pages[prefix + path + "/page.tsx"];
  if (exact) return { load: exact, params: {} };
  const parts = path.split("/");
  for (const [key, load] of Object.entries(pages)) {
    if (!key.includes("[")) continue;
    const pattern = key.slice(prefix.length, -"/page.tsx".length).split("/");
    if (pattern.length !== parts.length) continue;
    const params: Record<string, string> = {};
    const match = pattern.every((segment, index) => {
      if (!segment.startsWith("[")) return segment === parts[index];
      params[segment.slice(1, -1)] = decodeURIComponent(parts[index]);
      return true;
    });
    if (match) return { load, params };
  }
}

export default forwardRef<HTMLAnchorElement, any>(function Link(
  { href, replace, prefetch, scroll, onMouseEnter, onFocus, ...props },
  ref,
) {
  const url =
    typeof href === "string" ? href : href.pathname + "?" + new URLSearchParams(href.query);
  const warm = () => {
    if (
      prefetch !== false &&
      !(navigator as Navigator & { connection?: { saveData?: boolean } }).connection?.saveData
    )
      router.prefetch(url);
  };
  return (
    <a
      {...props}
      href={url}
      ref={ref}
      data-replace={replace ? "" : undefined}
      data-no-scroll={scroll === false ? "" : undefined}
      onMouseEnter={(e) => {
        onMouseEnter?.(e);
        warm();
      }}
      onFocus={(e) => {
        onFocus?.(e);
        warm();
      }}
    />
  );
});

export class Redirect {
  constructor(readonly path: string) {}
}
export function redirect(path: string): never {
  throw new Redirect(path);
}
export function notFound(): never {
  throw new Error("Page not found");
}
export { redirect as permanentRedirect };
export { useParams as routeParams };
