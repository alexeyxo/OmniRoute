import { NextResponse } from "next/server";
import { z } from "zod";
import {
  getRelayToken,
  updateRelayToken,
  deleteRelayToken,
  getRelayLogs,
  getRelayUsage,
  type RelayToken,
} from "@/lib/db/relayProxies";
import { isValidationFailure, validateBody } from "@/shared/validation/helpers";
import { requireManagementAuth } from "@/lib/api/requireManagementAuth";

function publicToken(token: RelayToken) {
  const { tokenHash: _hash, ...safe } = token;
  return safe;
}

const relayTokenPatchSchema = z
  .object({
    enabled: z.boolean().optional(),
    name: z.string().trim().min(1).optional(),
    description: z.string().optional(),
    comboId: z.string().trim().min(1).optional(),
    allowedModels: z.array(z.string().trim().min(1)).optional(),
    maxTokensPerRequest: z.number().int().positive().optional(),
    maxRequestsPerMinute: z.number().int().positive().optional(),
    maxRequestsPerDay: z.number().int().positive().optional(),
    maxCostPerDay: z.number().nonnegative().optional(),
  })
  .refine((value) => Object.keys(value).length > 0, "At least one update field is required");

// Relay tokens are credentials: reading, editing, toggling or revoking one stays
// authenticated even when the dashboard runs with login disabled (mirrors the
// ALWAYS_PROTECTED tier that covers this route's prefix).
export async function GET(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const authError = await requireManagementAuth(request, { alwaysRequireAuth: true });
  if (authError) return authError;
  const { id } = await params;
  const token = getRelayToken(id);
  if (!token) return NextResponse.json({ error: "Token not found" }, { status: 404 });

  // Get usage stats
  const now = Math.floor(Date.now() / 1000);
  const lastHour = getRelayUsage(id, now - 3600);
  const lastDay = getRelayUsage(id, now - 86400);
  const logs = getRelayLogs(id, 20);

  return NextResponse.json({
    ...publicToken(token),
    usage: { lastHour, lastDay },
    logs,
  });
}

export async function PATCH(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const authError = await requireManagementAuth(request, { alwaysRequireAuth: true });
  if (authError) return authError;
  const { id } = await params;
  let rawBody: unknown;
  try {
    rawBody = await request.json();
  } catch {
    return NextResponse.json({ error: "Invalid JSON body" }, { status: 400 });
  }
  const validation = validateBody(relayTokenPatchSchema, rawBody);
  if (isValidationFailure(validation)) {
    return NextResponse.json({ error: validation.error }, { status: 400 });
  }
  const token = updateRelayToken(id, validation.data);
  if (!token) return NextResponse.json({ error: "Token not found" }, { status: 404 });
  return NextResponse.json(publicToken(token));
}

export async function DELETE(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const authError = await requireManagementAuth(request, { alwaysRequireAuth: true });
  if (authError) return authError;
  const { id } = await params;
  deleteRelayToken(id);
  return NextResponse.json({ success: true });
}
