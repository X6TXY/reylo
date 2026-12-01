/** The dialects of the page's tabs, in their order: every dialect choice on the page is one. */
export const DIALECTS = ['Postgres', 'MySQL', 'SQLite', 'ClickHouse'] as const;
export type DialectName = (typeof DIALECTS)[number];

/** Dialects still in preview, shown with a quiet hairline pill beside their name. */
export const DIALECT_BADGES: Partial<Record<DialectName, string>> = {
  ClickHouse: 'Preview',
};
