import { t as tr } from "@ferrum/client";
// Money that needs a person: refunds waiting for a decision (Payments returns unwanted money itself), and
// book. Where each stands, in words, and which list it belongs on. Pure, so it is tested without a
// browser. The server keeps the states and what may follow each; this only says them.

export type Tone = "neutral" | "blue" | "green" | "amber" | "red" | "purple";

export interface Refund {
  id: string;
  version?: number;
  number?: string | null;
  order_number?: string | null;
  sales_order?: string | null;
  kind?: string | null;
  amount?: string | number | null;
  currency_code?: string | null;
  /** The payment (Payments) it gives back from; empty for a gift card's part. */
  payment?: string | null;
  payments_refund?: string | null;
  /** What Payments says of its refund: Requested (waiting for a person there), Approved, Sent, Succeeded, Failed. */
  payments_refund_status?: string | null;
  /** Kept for old fixtures and the order page's method: the way the order was paid. */
  gateway?: string | null;
  status?: string | null;
  requested_by?: string | null;
  approved_by?: string | null;
  approved_at?: string | null;
  refunded_at?: string | null;
  refund_reference?: string | null;
  refund_error?: string | null;
  booked?: boolean | null;
  booking_error?: string | null;
  decision_note?: string | null;
  note?: string | null;
  payment_reference?: string | null;
  created_at?: string | null;
  _titles?: Record<string, string>;
}

/** Where a thing waits: for a person's decision, for the gateway, or finished. */
export type Bucket = "decide" | "waiting" | "done";

export const BUCKETS: { id: Bucket; label: string }[] = [
  { id: "decide", get label() { return tr("Needs a decision"); } },
  { id: "waiting", get label() { return tr("With Payments"); } },
  { id: "done", get label() { return tr("Done"); } },
];

export function refundBucket(r: Refund): Bucket {
  switch (r.status) {
    case "Requested":
    case "Refund Failed":
      return "decide";
    case "Approved":
      return "waiting";
    // The money went; the books did not follow: a person puts that right.
    case "Refunded":
      return r.booked ? "done" : "decide";
    default:
      return "done";
  }
}

/** A gateway sends an approved refund within minutes; past this, a person should look. */
export const STUCK_MINUTES = 15;

export function stuck(approvedAt: string | null | undefined, now: Date = new Date()): boolean {
  if (!approvedAt) return false;
  const t = new Date(approvedAt).getTime();
  return Number.isFinite(t) && now.getTime() - t > STUCK_MINUTES * 60_000;
}

export interface Words {
  headline: string;
  detail: string;
  tone: Tone;
}

const KINDS: Record<string, string> = { Return: "goods coming back", Cancellation: "order cancelled before it shipped" };

export const gatewayName = (g?: string | null) => (g ? g.charAt(0).toUpperCase() + g.slice(1) : tr("the gateway"));

/** The refund's state as a person would say it. `money` writes an amount. */
export function refundWords(r: Refund, money: (v: unknown, code?: string | null) => string, now: Date = new Date()): Words {
  const who = r.requested_by ?? tr("Someone");
  const offline = r.gateway === "Manual" || r.gateway === "Cash on Delivery";
  switch (r.status) {
    case "Requested":
      return { headline: tr("Waiting for a decision"), detail: tr("{who} asked to send {value} back ({value2}).", { who, value: money(r.amount, r.currency_code), value2: KINDS[r.kind ?? ""] ?? "refund" }), tone: "amber" };
    case "Approved":
      if (offline && !r.payments_refund) return { headline: tr("Approved: waiting for you"), detail: tr("{gateway} has no provider to send it. Refund it yourself, then say you have.", { gateway: String(r.gateway) }), tone: "amber" };
      if (r.payments_refund_status === "Requested") return { headline: tr("Waiting for approval in Payments"), detail: tr("A person approves it in Payments before it is sent."), tone: "amber" };
      return stuck(r.approved_at, now)
        ? { headline: tr("Sent to Payments: not sent yet"), detail: tr("It should take a few minutes. Look at the refund in Payments."), tone: "amber" }
        : { headline: tr("Sent to Payments"), detail: tr("{value} goes back to the shopper.", { value: money(r.amount, r.currency_code) }), tone: "blue" };
    case "Refund Failed":
      return { headline: tr("Refund failed: {words}", { words: r.refund_error ?? tr("Payments could not send it") }), detail: tr("Approve it again to send a new refund."), tone: "red" };
    case "Refunded":
      return r.booked
        ? { headline: tr("Sent back"), detail: (r.refund_reference ? tr("{amount} went back ({reference}).", { amount: money(r.amount, r.currency_code), reference: String(r.refund_reference) }) : tr("{amount} went back.", { amount: money(r.amount, r.currency_code) })), tone: "green" }
        : { headline: tr("Sent back, but not in the books yet"), detail: r.booking_error ?? tr("Posting it to the books failed."), tone: "red" };
    case "Declined":
      return { headline: tr("Declined"), detail: r.decision_note ?? "", tone: "neutral" };
    default:
      return { headline: r.status ?? "", detail: "", tone: "neutral" };
  }
}

/** What is waiting for a person, for the badge on the tab. */
export function waiting(refunds: Refund[]): number {
  return refunds.filter((r) => refundBucket(r) === "decide").length;
}
