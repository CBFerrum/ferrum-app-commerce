// The store's page of the workspace's portal, "Your orders" at /portal/shop/: what a customer ordered and
// what they were billed, read from /api/app/commerce/orders and /invoices, which answer by the address the
// person signed in with (src/site.rs). The storefront's own /account page shows the same on the store's host.

import { useInfiniteQuery } from "@tanstack/react-query";
import { api, formatMoment, isolate, t } from "@ferrum/client";
import { Button, ListSkeleton, StatePanel, useShellTitle } from "@ferrum/kit";
import { amountText } from "./queues";

interface Document {
  number: string;
  date?: string | null;
  currency?: string | null;
  grand_total?: string | null;
  outstanding?: string | null;
}

/** One of the lists, a page at a time. */
function Documents({ kind, title, empty, row }: { kind: "orders" | "invoices"; title: string; empty: string; row: (d: Document) => string }) {
  const q = useInfiniteQuery({
    queryKey: ["commerce", "portal", kind],
    queryFn: ({ pageParam, signal }) => api.get<Record<string, Document[] | string | null>>(`/api/app/commerce/${kind}`, pageParam ? { cursor: pageParam } : {}, signal),
    initialPageParam: "",
    getNextPageParam: (last) => (last.next_cursor as string | null) || undefined,
  });
  const rows = q.data?.pages.flatMap((p) => (p[kind] as Document[] | undefined) ?? []) ?? [];
  return (
    <section className="stack" aria-labelledby={`shop-${kind}`}>
      <h2 id={`shop-${kind}`}>{title}</h2>
      {q.isPending ? <ListSkeleton /> : null}
      {q.isError ? <StatePanel kind="failed" error={q.error} onRetry={() => void q.refetch()} /> : null}
      {q.isSuccess && !rows.length ? <StatePanel kind="empty" title={empty} /> : null}
      {rows.length ? (
        <ul className="stack">
          {rows.map((d) => (
            <li key={d.number} className="row">
              <strong>{row(d)}</strong>
              <span className="muted">{formatMoment(d.date, { dateStyle: "medium" })}</span>
              <span>{amountText(d.grand_total, d.currency)}</span>
              {Number(d.outstanding) > 0 ? <span>{t("{amount} to pay", { amount: amountText(d.outstanding, d.currency) })}</span> : null}
            </li>
          ))}
        </ul>
      ) : null}
      {q.hasNextPage ? (
        <Button disabled={q.isFetchingNextPage} onClick={() => void q.fetchNextPage()}>
          {t("Show more")}
        </Button>
      ) : null}
    </section>
  );
}

export function PortalOrders() {
  useShellTitle(t("Your orders"));
  return (
    <div className="stack shop-portal">
      <div className="page-head">
        <div>
          <h1 className="page-title">{t("Your orders")}</h1>
          <p className="page-sub">{t("What you ordered, and what is still to pay.")}</p>
        </div>
      </div>
      <Documents kind="orders" title={t("Orders")} empty={t("Nothing ordered yet.")} row={(d) => isolate(t("Order {number}", { number: d.number }))} />
      <Documents kind="invoices" title={t("Invoices")} empty={t("No invoices yet.")} row={(d) => isolate(t("Invoice {number}", { number: d.number }))} />
    </div>
  );
}
