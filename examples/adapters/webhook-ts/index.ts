#!/usr/bin/env node
/**
 * Zero-dependency TypeScript reference adapter for ansi (adapter-v0).
 *
 * Opts into host-forwarded HTTP webhooks (`http: true`), optionally verifies
 * HMAC-SHA256 signatures via `WEBHOOK_SECRET`, emits `webhook.received`
 * events, and handles outbound `webhook.notify` deliveries.
 *
 * Runs directly on Node >= 22.6 with built-in TypeScript stripping (`node index.ts`).
 */

import { createHmac, timingSafeEqual } from "node:crypto";
import { createInterface } from "node:readline";

interface HttpFrame {
  op: "http";
  req: string;
  method: string;
  path: string;
  query: string;
  headers: Record<string, string>;
  body_b64: string;
}

interface DeliverFrame {
  op: "deliver";
  effect_key: string;
  operation: string;
  idempotency_key: string;
  payload: Record<string, unknown>;
}

interface AckFrame {
  op: "ack";
  req: string;
  event_id: string;
  inserted: boolean;
}

interface ErrorFrame {
  op: "error";
  req: string;
  error: string;
}

type HostFrame =
  | HttpFrame
  | DeliverFrame
  | AckFrame
  | ErrorFrame
  | { op: "shutdown" };

const MANIFEST = {
  id: "webhook",
  protocol_versions: [0],
  http: true,
  events: {
    "webhook.received": {
      type: "object",
      required: ["path", "body"],
      properties: {
        path: { type: "string" },
        body: { type: "object" },
      },
    },
    "webhook.notify": {
      type: "object",
      required: ["message"],
      properties: {
        message: { type: "string" },
      },
    },
  },
  operations: [
    {
      name: "webhook.notify",
      semantics: "at_least_once",
    },
  ],
  settings: ["WEBHOOK_SECRET"],
};

function send(frame: Record<string, unknown>): void {
  process.stdout.write(`${JSON.stringify(frame)}\n`);
}

function verifySignature(secret: string, rawBody: Buffer, header: string | undefined): boolean {
  if (!header) {
    return false;
  }
  const providedHex = header.startsWith("sha256=") ? header.slice("sha256=".length) : header;
  const expected = createHmac("sha256", secret).update(rawBody).digest();
  const provided = Buffer.from(providedHex, "hex");
  return provided.length === expected.length && timingSafeEqual(provided, expected);
}

if (process.argv.slice(2).includes("--describe")) {
  send(MANIFEST);
  process.exit(0);
}

const pendingHttp = new Map<string, string>();
let publishSeq = 0;

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on("line", (rawLine: string) => {
  const line = rawLine.trim();
  if (!line) {
    return;
  }
  const frame = JSON.parse(line) as HostFrame;

  if (frame.op === "shutdown") {
    rl.close();
    process.exit(0);
  }

  if (frame.op === "http") {
    const rawBody = Buffer.from(frame.body_b64, "base64");
    const secret = process.env.WEBHOOK_SECRET;
    if (secret && !verifySignature(secret, rawBody, frame.headers["x-signature-256"])) {
      send({
        op: "http_response",
        req: frame.req,
        status: 401,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ error: "invalid signature" }),
      });
      return;
    }

    let parsed: unknown;
    try {
      parsed = JSON.parse(rawBody.toString("utf8"));
    } catch {
      send({
        op: "http_response",
        req: frame.req,
        status: 400,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ error: "body must be a JSON object" }),
      });
      return;
    }

    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      send({
        op: "http_response",
        req: frame.req,
        status: 400,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ error: "body must be a JSON object" }),
      });
      return;
    }

    publishSeq += 1;
    const pubReq = `pub-${publishSeq}`;
    pendingHttp.set(pubReq, frame.req);
    send({
      op: "publish",
      req: pubReq,
      event_type: "webhook.received",
      idempotency_key: frame.headers["x-delivery-id"] || undefined,
      payload: { path: frame.path, body: parsed },
    });
    return;
  }

  if (frame.op === "ack") {
    const httpReq = pendingHttp.get(frame.req);
    if (httpReq) {
      pendingHttp.delete(frame.req);
      send({
        op: "http_response",
        req: httpReq,
        status: 202,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ accepted: true, event_id: frame.event_id }),
      });
    }
    return;
  }

  if (frame.op === "error") {
    const httpReq = pendingHttp.get(frame.req);
    if (httpReq) {
      pendingHttp.delete(frame.req);
      send({
        op: "http_response",
        req: httpReq,
        status: 422,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ error: frame.error }),
      });
    }
    return;
  }

  if (frame.op === "deliver") {
    send({
      op: "result",
      effect_key: frame.effect_key,
      status: "completed",
      result: {
        notified: true,
        message: frame.payload.message ?? "",
      },
    });
  }
});
