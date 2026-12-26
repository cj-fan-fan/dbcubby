import type zh from "./zh";

/** An English dictionary file: exactly the keys of its Chinese twin, any text. */
export type Strings<T> = { [K in keyof T]: string };

/** The English dictionary: every namespace of the Chinese one. */
export type Shape = { [N in keyof typeof zh]: Strings<(typeof zh)[N]> };
