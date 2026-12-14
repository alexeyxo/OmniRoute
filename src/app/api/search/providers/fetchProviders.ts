import { AIMLAPI_TOOLBOX_MAX_COST_USD } from "@omniroute/open-sse/config/aimlapiToolbox.ts";
import type { WebFetchProviderId } from "@omniroute/open-sse/config/webFetchProviders.ts";

// ---------------------------------------------------------------------------
// Fetch provider catalog metadata
// ---------------------------------------------------------------------------

interface FetchProviderDef {
  id: WebFetchProviderId;
  name: string;
  costPerQuery: number;
  fetchFormats: string[];
}

export const FETCH_PROVIDERS: FetchProviderDef[] = [
  {
    id: "firecrawl",
    name: "Firecrawl",
    costPerQuery: 0.002,
    fetchFormats: ["markdown", "html", "links", "screenshot"],
  },
  {
    id: "jina-reader",
    name: "Jina Reader (r.jina.ai)",
    costPerQuery: 0.0005,
    fetchFormats: ["markdown", "text"],
  },
  {
    id: "tavily-search",
    name: "Tavily Extract",
    costPerQuery: 0.001,
    fetchFormats: ["markdown", "text"],
  },
  {
    id: "tinyfish",
    name: "TinyFish Fetch",
    costPerQuery: 0,
    fetchFormats: ["markdown", "html"],
  },
  {
    id: "nimble-search",
    name: "Nimble Extract",
    costPerQuery: 0.005,
    fetchFormats: ["markdown", "html", "links", "screenshot"],
  },
  {
    id: "anysearch-search",
    name: "AnySearch",
    costPerQuery: 0,
    fetchFormats: ["markdown"],
  },
  {
    id: "parallel-search",
    name: "Parallel Extract",
    costPerQuery: 0.001,
    fetchFormats: ["markdown"],
  },
  {
    id: "keenable-search",
    name: "Keenable Fetch",
    costPerQuery: 0,
    fetchFormats: ["markdown"],
  },
  {
    id: "aimlapi",
    name: "AI/ML API Toolbox",
    costPerQuery: AIMLAPI_TOOLBOX_MAX_COST_USD,
    fetchFormats: ["markdown"],
  },
];
