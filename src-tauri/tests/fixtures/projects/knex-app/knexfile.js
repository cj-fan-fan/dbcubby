// Knex configuration per environment.
require("dotenv").config();

module.exports = {
  development: {
    client: "pg",
    connection: {
      host: "127.0.0.1",
      port: 5432,
      user: "n111_knex",
      password: process.env.DB_PASSWORD,
      database: "n111_knex_dev",
    },
  },
  test: {
    client: "sqlite3",
    connection: { filename: "./test.sqlite3" },
    useNullAsDefault: true,
  },
  production: {
    client: "postgresql",
    connection: process.env.DATABASE_URL,
    pool: { min: 2, max: 10 },
    apiKey: "n111_canary_knex",
  },
};
