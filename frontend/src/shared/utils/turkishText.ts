/** Turkish casing keeps dotted and dotless I distinct. Explicitly fold letters that NFD leaves intact. */
const TR_FOLD: Readonly<Record<string, string>> = {
  ı: "i",
  ş: "s",
  ğ: "g",
  ü: "u",
  ö: "o",
  ç: "c",
};

/** Trim and normalize text for accent-insensitive search with Turkish casing. */
export function normalizeForSearch(input: string | null | undefined): string {
  if (!input) return "";
  let s = input.toLocaleLowerCase("tr"); // İ→i, I→ı
  s = s.replace(/[ışğüöç]/g, (ch) => TR_FOLD[ch] ?? ch); // Fold Turkish letters.
  s = s.normalize("NFD").replace(/[̀-ͯ]/g, ""); // Remove remaining accents.
  return s.trim();
}

/** Check for a normalized substring. An empty query always matches. */
export function matchesSearch(
  text: string | null | undefined,
  query: string | null | undefined
): boolean {
  const q = normalizeForSearch(query);
  if (!q) return true;
  return normalizeForSearch(text).includes(q);
}

/**
 * Search keywords for an option of a picker that lowercases the query with the browser locale and
 * then does a plain substring match (the kit SearchableSelect). Returns the folded text and, when
 * it has an "i", the dotless spelling too: in a Turkish-locale browser an upper-case "I"
 * lowercases to "ı", so "OPENAI" reaches the picker as "openaı".
 */
export function searchKeywordsFor(input: string | null | undefined): string {
  const folded = normalizeForSearch(input);
  const dotless = folded.replace(/i/g, "ı");
  return dotless === folded ? folded : `${folded} ${dotless}`;
}

/**
 * Checks if `text` matches any whitespace-separated token in `query`.
 * Returns `true` if `query` is empty or if any token is found in `text`.
 * Full query match takes priority over token-level OR fallback.
 */
export function matchesAnyToken(
  text: string | null | undefined,
  query: string | null | undefined
): boolean {
  const q = normalizeForSearch(query);
  if (!q) return true;
  const normalizedText = normalizeForSearch(text);
  if (normalizedText.includes(q)) return true;
  return q
    .split(/\s+/)
    .filter(Boolean)
    .some((token) => normalizedText.includes(token));
}

const trCollator = new Intl.Collator("tr", {
  sensitivity: "base",
  numeric: true,
});

/** Compare display labels using Turkish collation and numeric order with base sensitivity. */
export function compareTr(a: string | null | undefined, b: string | null | undefined): number {
  return trCollator.compare(a ?? "", b ?? "");
}
