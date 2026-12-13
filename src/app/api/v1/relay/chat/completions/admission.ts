import { buildErrorBody } from "@omniroute/open-sse/utils/error";
import { CORS_HEADERS } from "@/shared/utils/cors";
import { recordRelayUsage, reserveRelayRequest, type RelayToken } from "@/lib/db/relayProxies";

const headers = { ...CORS_HEADERS, "Content-Type": "application/json" };

// Run after parsing the body. The initial rate check can become stale while
// requests are waiting for their input, so reserve atomically before forwarding.
export function admitRelayRequest(
  token: RelayToken,
  body: unknown,
  request: Request,
  startTime: number,
  clientIp: string,
  userAgent: string
): Response | null {
  let models: unknown;
  try {
    models = JSON.parse(token.allowedModels);
  } catch {
    models = null;
  }
  if (!Array.isArray(models) || !models.every((item) => typeof item === "string")) {
    return Response.json(buildErrorBody(500, "Internal server error"), { status: 500, headers });
  }
  const requested = (body as { model?: unknown })?.model;
  const model = typeof requested === "string" ? requested : "";
  if (
    models.length &&
    !models.some(
      (pattern) =>
        model === pattern || (pattern.endsWith("*") && model.startsWith(pattern.slice(0, -1)))
    )
  ) {
    return Response.json(buildErrorBody(403, `Model "${model}" not allowed by this relay token`), {
      status: 403,
      headers,
    });
  }
  const reservation = reserveRelayRequest(token);
  if (!reservation) {
    return Response.json(buildErrorBody(401, "Invalid relay token"), { status: 401, headers });
  }
  if (reservation.allowed) return null;
  recordRelayUsage(token.id, {
    requestId: request.headers.get("x-request-id") || undefined,
    status: "rate_limited",
    statusCode: 429,
    latencyMs: Date.now() - startTime,
    clientIp,
    userAgent,
  });
  return Response.json(buildErrorBody(429, "Rate limit exceeded"), {
    status: 429,
    headers: {
      ...headers,
      "Retry-After": String(reservation.resetIn),
      "X-RateLimit-Remaining": "0",
    },
  });
}
