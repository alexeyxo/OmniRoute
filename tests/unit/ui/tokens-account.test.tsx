// @vitest-environment jsdom
import React from "react";
import { cleanup, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { afterEach, beforeAll, it, expect, vi } from "vitest";
import type Tokens from "../../../src/app/(dashboard)/dashboard/tokens/page";

vi.mock("next-intl", () => ({
  useTranslations: () => (key: string) => key,
  useLocale: () => "en",
}));
let TokensPage: typeof Tokens;
beforeAll(async () => {
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  TokensPage = (await import("../../../src/app/(dashboard)/dashboard/tokens/page")).default;
}, 60000);
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function mockApi(keys: { id: string; name: string }[]) {
  const requests: { url: string; body?: Record<string, unknown> }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, opts?: RequestInit) => {
      const body = opts?.body ? JSON.parse(String(opts.body)) : undefined;
      requests.push({ url, body });
      if (url === "/api/keys") return Response.json({ keys });
      if (url === "/api/gamification/servers") return Response.json({ servers: [] });
      if (body) return Response.json({ code: "DEMO", success: true });
      const id = new URL(url, "http://localhost").searchParams.get("apiKeyId");
      if (url.includes("/transfer"))
        return Response.json({
          balance: id === "key/1" ? 32 : 60,
          history: [
            {
              id: 1,
              fromApiKeyId: "key/1",
              toApiKeyId: "key-2",
              amount: 9,
              createdAt: "2026-01-01T00:00:00Z",
            },
          ],
        });
      return Response.json({ invites: [] });
    })
  );
  return requests;
}
it("uses the selected key for the ledger and invites and clears stale data on a switch", async () => {
  const calls = mockApi([
    { id: "key/1", name: "Alice" },
    { id: "key-2", name: "Bob" },
  ]);
  render(<TokensPage />);
  await screen.findByRole("option", { name: /Alice/ });
  const select = screen.getByRole("combobox");
  expect(calls.some((c) => /transfer|invite/.test(c.url))).toBe(false);
  fireEvent.change(select, { target: { value: "key/1" } });
  await screen.findByText("tokensSent");
  expect(screen.getByText("32")).toBeTruthy();
  expect(calls.some((c) => c.url === "/api/gamification/invite?apiKeyId=key%2F1")).toBe(true);
  fireEvent.click(screen.getByRole("button", { name: "tokensCreateInvite" }));
  await screen.findByText("DEMO");
  expect(calls.some((c) => c.body?.apiKeyId === "key/1")).toBe(true);
  fireEvent.change(select, { target: { value: "key-2" } });
  await screen.findByText("tokensReceived");
  expect(screen.queryByText("DEMO")).toBeNull();
  expect(screen.getByText("60")).toBeTruthy();
  fireEvent.change(screen.getByPlaceholderText("tokensRecipientApiKeyIdPlaceholder"), {
    target: { value: "key/1" },
  });
  fireEvent.change(screen.getByPlaceholderText("0"), { target: { value: "3" } });
  fireEvent.click(screen.getByRole("button", { name: "tokensSendTokens" }));
  await waitFor(() =>
    expect(calls.some((c) => c.body?.fromApiKeyId === "key-2" && c.body?.amount === 3)).toBe(true)
  );
});
it("does not read or mutate an account when no key exists", async () => {
  const calls = mockApi([]);
  render(<TokensPage />);
  await screen.findByRole("option", { name: "none" });
  expect(
    (screen.getByRole("button", { name: "tokensCreateInvite" }) as HTMLButtonElement).disabled
  ).toBe(true);
  expect(calls.some((c) => /transfer|invite/.test(c.url))).toBe(false);
});

it("loads the only key without sending a placeholder id", async () => {
  const calls = mockApi([{ id: "key/1", name: "Alice" }]);
  render(<TokensPage />);
  await screen.findByText("tokensSent");
  expect(calls.some((c) => c.url === "/api/gamification/transfer?apiKeyId=key%2F1")).toBe(true);
  expect(calls.every((c) => !c.url.endsWith("/transfer") && !c.url.endsWith("/invite"))).toBe(true);
});
