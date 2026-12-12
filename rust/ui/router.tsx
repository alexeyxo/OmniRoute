import { forwardRef, useSyncExternalStore } from "react";

function navigate(path: string, replace: boolean) {
  const url = new URL(path, location.href);
  if (url.protocol !== "http:" && url.protocol !== "https:") return;
  if (url.href === location.href) return;
  if (url.origin === location.origin && url.pathname === location.pathname) {
    if (replace) history.replaceState(null, "", url);
    else history.pushState(null, "", url);
    window.dispatchEvent(new PopStateEvent("popstate"));
  } else if (replace) location.replace(url);
  else location.assign(url);
}

function subscribe(listener: () => void) {
  window.addEventListener("popstate", listener);
  return () => window.removeEventListener("popstate", listener);
}
let params = new URLSearchParams(location.search);
let query = location.search;
function getParams() {
  if (location.search !== query) {
    query = location.search;
    params = new URLSearchParams(query);
  }
  return params;
}
const router = {
  push: (path: string) => navigate(path, false),
  replace: (path: string) => navigate(path, true),
  refresh: () => {},
  back: () => history.back(),
  forward: () => history.forward(),
  prefetch: () => {},
};
export function useRouter() {
  return router;
}
export function usePathname() {
  return location.pathname;
}
export function useSearchParams() {
  return useSyncExternalStore(subscribe, getParams);
}
let current: Record<string, string> = {};
export function matchPage(path: string, pages: Record<string, () => Promise<unknown>>) {
  const prefix = "../../src/app/(dashboard)";
  const exact = pages[prefix + path + "/page.tsx"];
  if (exact) return exact;
  const parts = path.split("/");
  for (const [key, load] of Object.entries(pages)) {
    const pattern = key.slice(prefix.length, -"/page.tsx".length).split("/");
    if (pattern.length !== parts.length) continue;
    const values: Record<string, string> = {};
    const match = pattern.every((segment, index) => {
      if (!segment.startsWith("[")) return segment === parts[index];
      values[segment.slice(1, -1)] = decodeURIComponent(parts[index]);
      return true;
    });
    if (match) {
      current = values;
      return load;
    }
  }
}
export function useParams() {
  return current;
}
export default forwardRef<HTMLAnchorElement, any>(function Link(
  { href, replace, prefetch, scroll, ...props },
  ref
) {
  const url =
    typeof href === "string" ? href : href.pathname + "?" + new URLSearchParams(href.query);
  return <a {...props} href={url} ref={ref} />;
});
export function redirect(path: string) {
  location.replace(path);
  return null;
}
export function notFound(): never {
  throw new Error("Page not found");
}
export { redirect as permanentRedirect };
export { useParams as routeParams };
