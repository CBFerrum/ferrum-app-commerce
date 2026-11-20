// @vitest-environment jsdom
// The customer's page of the workspace's portal, "Your orders": what the server's /orders and /invoices answer for the person
// signed in (src/site.rs), a page at a time, with its empty and failed states.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { createMemoryRouter, RouterProvider } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PortalOrders } from "./Portal";
import { portalRoutes } from "./routes";

let orders: unknown = { orders: [], next_cursor: null };
let invoices: unknown = { invoices: [], next_cursor: null };
let refuse = false;
const asked: string[] = [];

beforeEach(() => {
  asked.length = 0;
  refuse = false;
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  (globalThis as { matchMedia?: unknown }).matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://localhost");
      asked.push(url.pathname + url.search);
      const json = (b: unknown, status = 200) => new Response(JSON.stringify(b), { status, headers: { "content-type": "application/json" } });
      if (refuse && url.pathname === "/api/app/commerce/orders") return json({ message: "the store could not answer" }, 500);
      if (url.pathname === "/api/app/commerce/orders") return json(orders);
      if (url.pathname === "/api/app/commerce/invoices") return json(invoices);
      return json({ error: "not found" }, 404);
    }),
  );
});
afterEach(() => vi.unstubAllGlobals());

async function show() {
  const host = document.createElement("div");
  document.body.append(host);
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = createMemoryRouter(portalRoutes(PortalOrders), { initialEntries: ["/"] });
  const root = createRoot(host);
  await act(async () => {
    root.render(
      <QueryClientProvider client={qc}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    );
  });
  for (let i = 0; i < 20; i++) await act(async () => void (await new Promise((r) => setTimeout(r, 20))));
  const text = host.textContent ?? "";
  await act(async () => root.unmount());
  host.remove();
  return text;
}

describe("Your orders on the portal", () => {
  it("says there is nothing yet, for orders and for invoices", async () => {
    const text = await show();
    expect(text).toContain("Your orders");
    expect(text).toContain("Nothing ordered yet.");
    expect(text).toContain("No invoices yet.");
  });

  it("lists the orders and the invoices with what is still to pay, and offers the next page", async () => {
    orders = { orders: [{ number: "SO-7", date: "2026-11-02", currency: "INR", grand_total: "522" }], next_cursor: "c2" };
    invoices = { invoices: [{ number: "SI-3", date: "2026-11-03", currency: "INR", grand_total: "522", outstanding: "100" }], next_cursor: null };
    const text = await show();
    expect(text).toContain("Order SO-7");
    expect(text).toContain("Invoice SI-3");
    expect(text).toContain("to pay");
    expect(text).toContain("Show more");
  });

  it("shows a failed request with a way to try again", async () => {
    refuse = true;
    const text = await show();
    expect(text).toContain("Try again");
  });
});
