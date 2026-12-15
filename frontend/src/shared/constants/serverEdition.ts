// Vite defines this flag only for the static UI served by the Rust binary.
// The Next.js and desktop builds keep the original feature set.
declare const __OMNIROUTE_SERVER_EDITION__: boolean;
export const SERVER_EDITION =
  typeof __OMNIROUTE_SERVER_EDITION__ !== "undefined" && __OMNIROUTE_SERVER_EDITION__;
