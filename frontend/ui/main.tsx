import { createRoot } from "react-dom/client";
import { IntlProvider } from "use-intl";
import { ThemeProvider } from "@/shared/components/ThemeProvider";
import Layout from "@/shared/components/layouts/DashboardLayout";
import { matchPage, routeParams } from "./router";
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
const pages = import.meta.glob([
  "../src/app/(dashboard)/dashboard/**/page.tsx",
  "!../src/app/(dashboard)/dashboard/{cli-code,cli-agents,tools/agent-bridge,tools/traffic-inspector,system/mitm-proxy,discovery,translator}/page.tsx",
  "!../src/app/(dashboard)/dashboard/page.tsx",
]);
const locales = import.meta.glob("../src/i18n/messages/*.json");
async function start() {
  const path =
    location.pathname === "/home"
      ? "/dashboard"
      : location.pathname.replace(/\/$/, "") || "/dashboard";
  if (/^\/dashboard\/cli-(code|agents)\/(antigravity|kiro)$/.test(path)) {
    location.replace(path.slice(0, path.lastIndexOf("/")));
    return;
  }
  const isDashboard = path.startsWith("/dashboard");
  let machineId = "";
  if (isDashboard) {
    const res = await fetch("/api/settings");
    if (res.status === 401) {
      location.replace("/login");
      return;
    }
    if (!res.ok) throw Error("Settings unavailable");
    const settings = await res.json();
    if (!settings.setupComplete && path !== "/dashboard/onboarding") {
      location.replace("/dashboard/onboarding");
      return;
    }
    machineId = settings.machineId;
  }
  if (
    ["/dashboard/playground", "/dashboard/translator", "/dashboard/search-tools"].includes(path)
  ) {
    const { loader } = await import("@monaco-editor/react");
    loader.config({ paths: { vs: "/monaco/vs" } });
  }
  const routes = {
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
  const load = routes[path] ?? matchPage(path, pages);
  if (!load) throw Error("Page not found");
  const locale =
    document.cookie
      .split("; ")
      .find((c) => c.startsWith(LOCALE_COOKIE + "="))
      ?.split("=")[1] || DEFAULT_LOCALE;
  const lang = locales["../src/i18n/messages/" + locale + ".json"] ? locale : DEFAULT_LOCALE;
  const [{ default: Page }, { default: messages }] = await Promise.all([
    load(),
    locales["../src/i18n/messages/" + lang + ".json"](),
  ]);
  setMessages(lang, messages);
  document.documentElement.lang = lang;
  document.documentElement.dir = RTL_LOCALES.includes(lang) ? "rtl" : "ltr";
  // The setup wizard runs before login. The sidebar polls administrator-only APIs.
  const showDashboard = isDashboard && path !== "/dashboard/onboarding";
  const props = {
    machineId,
    params: Promise.resolve(routeParams()),
    searchParams: Promise.resolve(Object.fromEntries(new URLSearchParams(location.search))),
  };
  const view = Page.constructor.name === "AsyncFunction" ? await Page(props) : <Page {...props} />;
  createRoot(document.getElementById("root")).render(
    <IntlProvider locale={lang} messages={messages}>
      <ThemeProvider>{showDashboard ? <Layout>{view}</Layout> : view}</ThemeProvider>
    </IntlProvider>
  );
}
start().catch((e) => {
  console.error(e);
  document.getElementById("root").textContent = e.message;
});
