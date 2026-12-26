import { defineConfig } from "drizzle-kit";
const host = getHost();

export default defineConfig({
  dialect: "mysql",
  dbCredentials: {
    host,
    user: "n111_web",
    password: `${process.env.WEB_PW}`,
    database: "n111_web",
  },
});
