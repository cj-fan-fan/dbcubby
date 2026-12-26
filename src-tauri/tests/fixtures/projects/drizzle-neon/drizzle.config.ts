import { defineConfig } from "drizzle-kit";

// An unrelated secret in the same file (leak test).
export const stripe = { apiKey: "n111_canary_drizzle" };

export default defineConfig({
  schema: "./src/db/schema.ts",
  out: "./drizzle",
  dialect: "postgresql",
  dbCredentials: {
    url: process.env.DATABASE_URL!,
  },
});
