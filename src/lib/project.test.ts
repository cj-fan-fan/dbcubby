import { describe, expect, it } from "vitest";

import { knownScheme, looksLikeConnectionString, pasteProblem } from "./project";

describe("looksLikeConnectionString", () => {
  it("takes real strings", () => {
    for (const s of [
      "postgres://u:p@db.example.com:5432/app",
      "postgresql:///app?host=/var/run/postgresql",
      "mongodb://a:27017,b:27017/app?replicaSet=rs0",
      "mongodb+srv://u:p@cluster0.abcd.mongodb.net/app",
      "redis://:secret@localhost:6379/0",
      "mysql://root@[::1]:3306/app",
      "jdbc:postgresql://localhost/app",
      "sqlite:///tmp/x.db",
      "file:./dev.db",
      "host=localhost dbname=app user=me",
    ]) {
      expect(looksLikeConnectionString(s), s).toBe(true);
    }
  });

  it("refuses strings with no host (1.11.0)", () => {
    for (const s of ["mongodb://,", "mongodb://u:p@,,/db", "postgres://", "postgres://u:p@/db", "redis://a,,b", "https://example.com", "hello"]) {
      expect(looksLikeConnectionString(s), s).toBe(false);
    }
  });
});

describe("pasteProblem (1.15.0)", () => {
  it("says the port isn't a number, or that there is no host", () => {
    expect(pasteProblem("postgres://dbclient@localhost:abc/dbclient")).toEqual({ kind: "port", port: "abc" });
    expect(pasteProblem("mysql://root:pw@db.example.com:33o6/shop")).toEqual({ kind: "port", port: "33o6" });
    expect(pasteProblem("mongodb://a:27017,b:x1/test")).toEqual({ kind: "port", port: "x1" });
    expect(pasteProblem("redis://[::1]:po/0")).toEqual({ kind: "port", port: "po" });
    expect(pasteProblem("postgres://user@/db")).toEqual({ kind: "host" });
    expect(pasteProblem("postgres://user@:5432/db")).toEqual({ kind: "host" });
  });
  it("nothing to say about good strings or other text", () => {
    for (const s of ["postgres://u@localhost:5432/db", "postgresql:///db?host=/var/run/postgresql", "mongodb://a:1,b:2/x", "redis://[::1]:6379/0", "mysql://h/db", "hello", "https://example.com:abc"]) {
      expect(pasteProblem(s), s).toBeNull();
    }
  });
  it("no @: a user and a password without a host, not a bad port; the password isn't shown", () => {
    for (const s of ["postgres://user:pass", "postgres://user:p4ss/db", "mysql://root:secret"]) expect(pasteProblem(s), s).toEqual({ kind: "host" });
    // A pooler's user name has a dot, like a host: nothing is claimed.
    expect(pasteProblem("postgres://postgres.abcdef:pass")).toBeNull();
    expect(pasteProblem("postgres://localhost:abc/db")).toEqual({ kind: "port", port: "abc" });
    expect(pasteProblem("postgres://127.0.0.1:54x")).toEqual({ kind: "port", port: "54x" });
  });
  it("never shows part of a password with an unencoded / as a port", () => {
    // `p/ss` cut at the slash: what looks like a port is the password's beginning.
    expect(pasteProblem("postgres://user:secr/et@localhost:5432/db")).toBeNull();
  });
  it("knownScheme", () => {
    expect(knownScheme("postgres://x")).toBe(true);
    expect(knownScheme("https://x")).toBe(false);
  });
});
