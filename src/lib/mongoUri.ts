// MongoDB connection strings in the connection form. They are read while being typed, so nothing
// here may throw: an error while rendering empties the whole window.
import type { ConnectionConfig } from "@/lib/types";

/** Percent-decoded; as it is when it isn't valid (`ad%min`, or half typed): decodeURIComponent throws. */
function decoded(s: string): string {
  try {
    return decodeURIComponent(s);
  } catch {
    return s;
  }
}

/** Best-effort host form from a simple single-host connection string. */
export function parseMongoUri(uri: string): Partial<ConnectionConfig> | null {
  const m = /^mongodb:\/\/(?:([^:@/]*)(?::[^@/]*)?@)?([^/?,:]+)(?::(\d+))?\/?([^?]*)(?:\?(.*))?$/.exec(uri.trim());
  if (!m) return null;
  const params = new URLSearchParams(m[5] ?? "");
  return {
    user: m[1] ? decoded(m[1]) : null,
    host: m[2],
    port: m[3] ? Number(m[3]) : 27017,
    database: m[4] ? decoded(m[4]) : null,
    authSource: params.get("authSource"),
    sslMode: params.get("tls") === "true" || params.get("ssl") === "true" ? "verify-full" : "disable",
  };
}

/** `user@host` for the suggested name of a connection; "" when the string can't be read. */
export function mongoUriName(uri: string): string {
  const m = /^mongodb(?:\+srv)?:\/\/(?:([^:@/]*)(?::[^@/]*)?@)?([^/?,]+)/.exec(uri.trim());
  if (!m) return "";
  return m[1] ? `${decoded(m[1])}@${m[2]}` : m[2];
}
