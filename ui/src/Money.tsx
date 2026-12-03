// Money that needs a person, on one screen: refunds waiting for a decision, refunds Payments is sending, and those
// finished. Unwanted money (a payment taken after its order stopped wanting it) is returned by the Payments app: one
// line points there. What is waiting shows first, and on the tab.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useMemo } from "react";
import { useSearchParams } from "react-router";
import { EmptyState, ErrorState, ListSkeleton, StatePanel, useLiveEntity, useShellTitle } from "@ferrum/kit";
import { list, soft, useRights } from "./data";
import { RefundRow } from "./Decisions";
import { BUCKETS, type Bucket, type Refund, refundBucket } from "./standing";
import { Tabs } from "./Tabs";
import { t, isolate } from "@ferrum/client";

const REFUND_FIELDS =
  "number,sales_order,order_number,kind,amount,currency_code,payment,payments_refund,payments_refund_status,status,requested_by,approved_by,approved_at,refunded_at,refund_reference,refund_error,booked,booking_error,decision_note,note,created_at";
const LIMIT = 100;

const NOTHING: Record<Bucket, [string, string]> = {
  get decide(): [string, string] { return [t("Nothing needs a decision"), t("No refund is waiting.")]; },
  get waiting(): [string, string] { return [t("Nothing is with Payments"), t("Refunds you approve show here until Payments has sent them.")]; },
  get done(): [string, string] { return [t("Nothing finished yet"), t("Refunds that were sent or declined show here.")]; },
};

export function Money() {
  useShellTitle(t("Money"));
  const rights = useRights();
  const qc = useQueryClient();
  const [sp, setSp] = useSearchParams();
  const tab = (BUCKETS.find((b) => b.id === sp.get("tab"))?.id ?? "decide") as Bucket;
  const q = useQuery({
    enabled: rights.seesMoney,
    queryKey: ["commerce", "money"],
    queryFn: async ({ signal }) => ({ refunds: await soft(list<Refund>("OrderRefund", { fields: REFUND_FIELDS, sort: "created_at desc", limit: LIMIT, titles: "true" }, signal)) }),
  });
  const refresh = useCallback(() => void qc.invalidateQueries({ queryKey: ["commerce"] }), [qc]);
  useLiveEntity("OrderRefund", refresh);

  const buckets = useMemo(() => {
    const out: Record<Bucket, { refunds: Refund[] }> = { decide: { refunds: [] }, waiting: { refunds: [] }, done: { refunds: [] } };
    for (const r of q.data?.refunds ?? []) out[refundBucket(r)].refunds.push(r);
    return out;
  }, [q.data]);

  if (!rights.ready) return <ListSkeleton rows={4} />;
  if (!rights.seesMoney) {
    return (
      <StatePanel kind="denied">{t("Refunds and payments that need a decision are for the store's managers. Ask an administrator for the Website Manager role.")}</StatePanel>
    );
  }
  const here = buckets[tab];
  const size = (b: Bucket) => buckets[b].refunds.length;
  const body = q.error ? (
    <ErrorState error={q.error} onRetry={() => void q.refetch()} />
  ) : !q.data ? (
    <ListSkeleton rows={4} />
  ) : size(tab) === 0 ? (
    <EmptyState title={NOTHING[tab][0]} icon="check">
      {isolate(NOTHING[tab][1])}
    </EmptyState>
  ) : (
    <>
      {here.refunds.length > 0 && (
        <section aria-labelledby="m-refunds">
          <h2 className="cm-group" id="m-refunds">
            {t("Refunds")}
          </h2>
          <ul className="cm-moneys">
            {here.refunds.map((r) => (
              <RefundRow key={r.id} r={r} rights={rights} onChange={refresh} />
            ))}
          </ul>
        </section>
      )}
      {tab === "done" && q.data.refunds.length >= LIMIT && <p className="faint">{t("Showing the latest {LIMIT}.", { LIMIT })}</p>}
    </>
  );

  return (
    <div className="cm-page">
      <header className="cm-head">
        <div>
          <Tabs />
          <p className="faint">
            <a href="/payments">{t("Unwanted money is returned by Payments")}</a>
          </p>
          <p className="page-sub" aria-live="polite">
            {q.data ? (size("decide") ? t("{value} waiting for a decision", { value: size("decide") }) : t("Nothing is waiting for a decision")) : " "}
          </p>
        </div>
      </header>
      <div className="cm-stages" role="tablist" aria-label={t("Money")}>
        {BUCKETS.map((b) => (
          <button key={b.id} type="button" role="tab" aria-selected={tab === b.id} onClick={() => setSp(b.id === "decide" ? {} : { tab: b.id }, { replace: true })}>
            {isolate(b.label)}
            {q.data && b.id !== "done" && <span className="cm-stage-n">{size(b.id)}</span>}
          </button>
        ))}
      </div>
      {body}
    </div>
  );
}
