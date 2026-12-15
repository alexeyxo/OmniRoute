import { hasDashboardEdits, setNavigating } from "@/shared/utils/dashboardNavigation";
import { createRoot } from "react-dom/client";
import { IntlProvider } from "use-intl";
import { ThemeProvider } from "@/shared/components/ThemeProvider";
import Layout from "@/shared/components/layouts/DashboardLayout";
import { Fragment, type ComponentType, type ReactNode } from "react";
import {
  dashboardPath,
  installNavigation,
  matchPage,
  Redirect,
  RouteContext,
  type Route,
  type Mode,
} from "./router";
import { setMessages } from "./translations";
import { LOCALE_COOKIE, DEFAULT_LOCALE, RTL_LOCALES } from "@/i18n/config";
import "@fontsource/inter/400.css";
import "@fontsource/inter/500.css";
import "@fontsource/inter/600.css";
import "@fontsource/inter/700.css";
import "@fontsource/inter/900.css";
import "@fontsource/inter/400-italic.css";
import "@fontsource/inter/500-italic.css";
import "@fontsource/inter/600-italic.css";
import "@fontsource/inter/700-italic.css";
import "@fontsource/vazirmatn/400.css";
import "@fontsource/vazirmatn/500.css";
import "@fontsource/vazirmatn/600.css";
import "@fontsource/vazirmatn/700.css";
import "@/app/globals.css";
const pages = import.meta.glob<{ default: ComponentType<any> }>([
  "../src/app/(dashboard)/dashboard/**/page.tsx",
  "!../src/app/(dashboard)/dashboard/{cli-code,cli-agents,tools/agent-bridge,tools/traffic-inspector,system/mitm-proxy,discovery,translator}/page.tsx",
  "!../src/app/(dashboard)/dashboard/page.tsx",
]);
const locales = import.meta.glob<{ default: Record<string, any> }>("../src/i18n/messages/*.json");
const routes: Record<string, () => Promise<{ default: ComponentType<any> }>> = {
  "/login": () => import("@/app/login/page"),
  "/dashboard": () => import("@/app/(dashboard)/dashboard/HomePageClient"),
  "/dashboard/translator": () =>
    import("@/app/(dashboard)/dashboard/translator/TranslatorPageClient"),
  "/dashboard/cli-code": () => import("@/app/(dashboard)/dashboard/cli-code/CliCodePageClient"),
  "/dashboard/cli-agents": () =>
    import("@/app/(dashboard)/dashboard/cli-agents/CliAgentsPageClient"),
  "/callback": () => import("@/app/callback/page"),
  "/forgot-password": () => import("@/app/forgot-password/page"),
};

const root = createRoot(document.getElementById("root")!);
let active: Route | undefined;
let currentView: ReactNode;
let lastUrl = location.href;
let pending: AbortController | undefined;
let machineId = "";
let lang: string;
let messages: Record<string, any>;

function pageFor(path: string) {
  const load = routes[path];
  return load ? { load, params: {} } : matchPage(path, pages);
}

function prefetch(url: URL) {
  // Dynamic imports share the browser's module cache. Never run the page or load its data here.
  try {
    void pageFor(url.pathname)
      ?.load()
      .catch(() => {});
  } catch {
    // A malformed path should not break the page on hover.
  }
}

async function loadMessages() {
  const locale =
    document.cookie
      .split("; ")
      .find((c) => c.startsWith(LOCALE_COOKIE + "="))
      ?.split("=")[1] || DEFAULT_LOCALE;
  const selected = locales["../src/i18n/messages/" + locale + ".json"] ? locale : DEFAULT_LOCALE;
  if (selected === lang) return;
  const bundle = await locales["../src/i18n/messages/" + selected + ".json"]();
  lang = selected;
  messages = bundle.default;
  setMessages(lang, messages);
  document.documentElement.lang = lang;
  document.documentElement.dir = RTL_LOCALES.includes(lang) ? "rtl" : "ltr";
}

async function checkSession(path: string, signal: AbortSignal) {
  if (!path.startsWith("/dashboard")) return;
  // Keep only the shell's machine ID. The server still validates the session on each transition.
  if (active) {
    const status = await fetch("/api/auth/status", { signal, cache: "no-store" });
    if (status.ok && (await status.json()).authenticated) return;
  }
  // Also supports standalone installations without a login requirement.
  const res = await fetch("/api/settings", { signal, cache: "no-store" });
  if (res.status === 401) throw new Redirect("/login");
  if (!res.ok) throw Error("Settings unavailable");
  const settings = await res.json();
  if (!settings.setupComplete && path !== "/dashboard/onboarding") {
    throw new Redirect("/dashboard/onboarding");
  }
  signal.throwIfAborted();
  machineId = settings.machineId;
}

async function prepare(url: URL, path: string, signal: AbortSignal) {
  if (/^\/dashboard\/cli-(code|agents)\/(antigravity|kiro)$/.test(path)) {
    throw new Redirect(path.slice(0, path.lastIndexOf("/")));
  }
  const match = pageFor(path);
  if (!match) throw Error("Page not found");
  const editor =
    ["/dashboard/playground", "/dashboard/translator", "/dashboard/search-tools"].includes(path) &&
    import("@monaco-editor/react").then(({ loader }) => {
      loader.config({ paths: { vs: "/monaco/vs" } });
    });
  const [{ default: Page }] = await Promise.all([
    match.load(),
    checkSession(path, signal),
    loadMessages(),
    editor,
  ]);
  signal.throwIfAborted();
  const props = {
    machineId,
    params: Promise.resolve(match.params),
    searchParams: Promise.resolve(Object.fromEntries(url.searchParams)),
  };
  const view =
    Page.constructor.name === "AsyncFunction" ? (
      await (Page as (pageProps: typeof props) => Promise<ReactNode>)(props)
    ) : (
      <Page {...props} />
    );
  return { params: match.params, view };
}

function render(route: Route, view: ReactNode) {
  if (!active && dashboardPath(route.pathname)) installNavigation(visit, prefetch);
  lastUrl = location.href;
  active = route;
  currentView = view;
  root.render(
    <IntlProvider locale={lang} messages={messages}>
      <RouteContext.Provider value={route}>
        <ThemeProvider>
          {dashboardPath(route.pathname) ? (
            <Layout>
              <Fragment key={route.pathname}>{view}</Fragment>
            </Layout>
          ) : (
            view
          )}
        </ThemeProvider>
      </RouteContext.Provider>
    </IntlProvider>,
  );
}

async function visit(url: URL, mode: Mode, scroll: boolean, confirmed = false): Promise<void> {
  pending?.abort();
  const controller = new AbortController();
  pending = controller;
  const { signal } = controller;
  const path =
    url.pathname === "/home" ? "/dashboard" : url.pathname.replace(/\/$/, "") || "/dashboard";
  const samePage = active?.pathname === path && mode !== "refresh";
  if (
    active &&
    !samePage &&
    mode !== "refresh" &&
    !confirmed &&
    hasDashboardEdits() &&
    !window.confirm(messages.apiManager.unsavedChangesWarning)
  ) {
    if (mode === "pop") history.pushState(null, "", lastUrl);
    setNavigating(false);
    return;
  }
  setNavigating(!samePage);
  if (samePage && (mode === "push" || mode === "replace") && url.href === location.href) return;
  try {
    // Defer both the URL change and the content swap until the destination is ready.
    // A newer click wins even when an earlier import finishes last.
    const { params, view } = samePage
      ? { params: active!.params, view: currentView }
      : await prepare(url, path, signal);
    if (signal.aborted) return;
    if (mode === "replace") history.replaceState(null, "", url);
    if (mode === "push" && url.href !== location.href) history.pushState(null, "", url);
    render({ pathname: path, params, search: url.searchParams }, view);
    if (!samePage) {
      requestAnimationFrame(() => {
        if (signal.aborted) return;
        if (url.hash) document.getElementById(url.hash.slice(1))?.scrollIntoView();
        else if (scroll || mode === "pop")
          document.getElementById("dashboard-scroll")?.scrollTo(0, 0);
      });
    }
  } catch (error) {
    if (signal.aborted) return;
    if (error instanceof Redirect) {
      const destination = new URL(error.path, url);
      if (destination.origin === location.origin && dashboardPath(destination.pathname)) {
        return visit(destination, mode === "push" ? "push" : "replace", scroll, true);
      }
      location.replace(destination);
      return;
    }
    console.error(error);
    if (!active)
      root.render(
        <p role="alert">{error instanceof Error ? error.message : "Page unavailable"}</p>,
      );
    else if (mode === "pop") location.reload();
    else location.assign(url);
  } finally {
    if (!signal.aborted) setNavigating(false);
  }
}
void visit(new URL(location.href), "pop", false);
