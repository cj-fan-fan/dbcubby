// 术语表 (1.15.0): static explanations of database words, one file per language, loaded the
// first time a term is shown (never with the main bundle, never from the network or AI).

export type TermId =
  | "table"
  | "rowColumn"
  | "primaryKey"
  | "foreignKey"
  | "virtualRelation"
  | "index"
  | "unique"
  | "null"
  | "notNull"
  | "defaultValue"
  | "dataType"
  | "transaction"
  | "commitRollback"
  | "lock"
  | "migration"
  | "schema"
  | "database"
  | "connectionString"
  | "connectionPool"
  | "production"
  | "readOnly"
  | "backup"
  | "rls"
  | "serviceRole"
  | "sql"
  | "view"
  | "permission"
  | "sensitive"
  | "tls"
  | "collection"
  | "redisKey";

export interface GlossaryEntry {
  id: TermId;
  /** The word as shown in the list. */
  term: string;
  /** One sentence, shown on hover. */
  short: string;
  /** An everyday example. */
  example: string;
  /** What it is called and where it lives in the user's project. */
  project: { tool: string; text: string }[];
  see: TermId[];
}

export type Glossary = Record<TermId, GlossaryEntry>;
