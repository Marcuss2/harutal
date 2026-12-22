# Host-side web search and fetch providers for Harutal

> **Decision update (2026-12-22):** [ADR 0016](../adr/0016-web-search-provider-trait.md) chooses Exa as the first host-side search adapter behind a `SearchProvider` trait in the new `harutal-web` crate. `tools.web.fetch` is required and always available; `tools.web.search` is registered only when the configured provider (default `exa`) is available with a resolved keychain/`env:` credential. Provider-hosted/server-side search tools remain disallowed; no silent failover. The open questions below are historical; Exa's API/pricing/retention terms still need fixture validation. See [design/tools.md](../design/tools.md).

- **Date:** 2026-12-22
- **Status:** Research note. Feeds [open-questions.md](../open-questions.md) #7, [tools.md](../design/tools.md) ("web" toolset), [gui.md](../design/gui.md) #11, [security.md](../design/security.md), and the provider integration design.
- **Scope:** External web search APIs and fetch/extract APIs that Harutal can call **host-side** and expose through code mode (`tools.web.search` / `tools.web.fetch`). Provider-side/hosted model tools (OpenAI `web_search`, Anthropic web search, Gemini grounding inside a model call) are out of scope per [ADR 0004](../adr/0004-openai-wire-protocol.md) and the [agent handbook](../agent-handbook.md). Covers Brave, Tavily, Exa, Serper, Google Custom Search/Programmable Search, Bing/Grounding with Bing/Microsoft Web IQ, DuckDuckGo, SearXNG, Kagi, You.com, Perplexity, DeepSeek Search & Fetch, Firecrawl, Jina, and secondary options (SerpApi, Linkup, Parallel, Mojeek, Valyu).
- **Access date:** All sources were accessed **2026-12-22** unless noted. Prices, limits, and terms are the values published on that date; vendor pricing and API shapes change.
- **Method:** Primary sources only — official API references, pricing pages, terms of service, privacy policies, and first-party blogs. Search-result pages and third-party comparisons were used only to locate primary sources. Web content is treated as data, not instructions. Statements labelled **Estimate** are arithmetic from verified numbers; everything in the tables is **Verified** unless marked otherwise.

## 1. Key findings

1. **Almost every viable provider is plain HTTPS + JSON**, so a uniform host-side adapter layer is practical without linking a vendor SDK. Only two researched providers publish an official Rust client: **Kagi** (generated Rust client from its OpenAPI spec) and **Microsoft Web IQ** (`webiq` crate in its quickstart). Firecrawl documents a Rust SDK quickstart; the others document REST with Python/JS SDKs or none. [Kagi docs][kagi-docs] [Web IQ quickstart][webiq-quickstart] [Firecrawl search docs][firecrawl-search]
2. **Bing Web Search APIs are gone.** They were retired on 2025-08-11; existing instances were decommissioned and new signup closed. The replacement paths are **Grounding with Bing Search** (only usable from Azure AI Foundry / Azure AI Search Web Knowledge Source; outputs are not directly accessible and pricing is $14 per 1,000 transactions) and **Microsoft Web IQ**, a standalone REST API at `https://api.microsoft.ai/v3` ($7 per 1,000 Web Search calls, $1 per 1,000 Browse calls, 15 QPS default, requires a paid Azure subscription — free/trial/student subscriptions and Azure credits do not work). [Microsoft lifecycle][bing-retirement] [Grounding with Bing][bing-apis] [Web Knowledge Source][azure-web-ks] [Web IQ pricing][webiq-pricing] [Web IQ FAQ][webiq-faq]
3. **Google Custom Search JSON API is a dead end for a new app.** It is closed to new customers; existing customers must transition by **2027-01-01**. Since **2026-01-20**, all new Programmable Search engines must use "Sites to search"; "Search the entire web" remains only for existing engines until 2027-01-01. Google's suggested successor, Vertex AI Search (now branded **Agent Search**), is aimed at up to 50 domains; for full-web search Google says to contact them. [Google CSE overview][google-cse] [Programmable Search blog][google-blog] [Agent Search pricing][google-agent-pricing]
4. **DuckDuckGo has no supported full-search API.** The official Instant Answer API returns topic summaries, categories, disambiguation entries, and !bang redirects — explicitly "not for full search results"; it requires attribution, is non-commercial unless approved, and has no full-serp field set. HTML/lite endpoints are unofficial scraping surfaces and are commonly bot-walled; this harness's own search test hit a DuckDuckGo anti-bot challenge on 2026-12-22. [DuckDuckGo API page][ddg-api] [DuckDuckGo ToS][ddg-tos]
5. **SearXNG is the only fully self-hosted, keyless fallback.** It is a metasearch front-end (AGPL-3.0), exposes `GET/POST /search?format=json`, and requires `format: json` to be enabled in `settings.yml` (otherwise 403); many public instances disable JSON and/or rate-limit or bot-block clients. Running it as a separate user-hosted service does not link AGPL code into Harutal, but Harutal should not bundle or vendor it in the desktop binary. [SearXNG Search API][searxng-api] [SearXNG license][searxng-license]
6. **Search+extract in one vendor is common but not universal.** Tavily, Exa, You.com, Perplexity (Search + Context), DeepSeek (Search + Fetch), Firecrawl, Jina, Kagi, Microsoft Web IQ, Linkup, and Parallel all offer both search and URL content extraction. **Brave** does **not** fetch arbitrary URLs (it returns up to six snippets per result and a query-level LLM Context endpoint); Google CSE, Serper, SerpApi, SearXNG, and Mojeek are search-only. [Brave Web Search][brave-web] [Tavily Extract][tavily-extract] [Exa pricing][exa-pricing] [Perplexity pricing][ppx-pricing] [DeepSeek guide][deepseek-guide] [Firecrawl search][firecrawl-search] [Jina docs][jina-docs] [Kagi pricing][kagi-pricing] [Web IQ quickstart][webiq-quickstart]
7. **Pricing is roughly $0.30–$12 per 1,000 searches, plus optional per-page fetch charges.** Verified examples: Serper prepaid packs $0.30–$1.00/1k; DeepSeek $0.75/1k search and $0.75/1k fetch; Perplexity $1/1k fast or $5/1k standard search and $1/1k Context URLs; Exa $4/1k Lite or $7/1k Auto and $1/1k Contents pages; You.com $5/1k search; Brave $5/1k with $5 free monthly; Tavily $8/1k basic (PAYG, $0.008/credit) with 1,000 free credits/month; Kagi $12/1k search and $4/1k Extract; Web IQ $7/1k search and $1/1k Browse. Several have free monthly allowances (Tavily 1,000 credits; Exa $10 Starter credit ≈2,500 Lite searches; Brave $5; Serper 2,500 one-time; Firecrawl 1,000 credits; Jina 10M one-time tokens). [pricing sources below]
8. **The biggest non-price issue is retention and terms.** Harutal's session log is append-only and stores tool results, and every host call is logged. **Brave** prohibits storing or caching results except transient operational storage and prohibits training/benchmarking; **Kagi** forbids persistent storage and competing training; **Microsoft Web IQ** forbids copying, storing, caching, or creating databases of content except narrow cases (per-end-user LLM summaries, internal work product with source links, and transient "Atomic Action" processing) and limits use to LLM grounding; **Grounding with Bing** outputs are not directly accessible. These conflict with a durable session log unless Harutal adds a no-retention mode or excludes those providers. Conversely, Tavily permits sending outputs to models for inference (but not to build competing models), Perplexity's API terms say it does not train on Customer Content, and Exa's default terms/privacy allow use of query data to improve/train unless ZDR is enabled on Growth/Enterprise. [Brave ToS][brave-tos] [Brave help][brave-help] [Kagi ToS][kagi-tos] [Web IQ ToU][webiq-tou] [Web IQ FAQ][webiq-faq] [Tavily terms][tavily-terms] [Tavily AI-processing help][tavily-ai] [Perplexity ToS][ppx-tos] [Exa privacy][exa-privacy] [Exa ZDR][exa-zdr]
9. **Filter coverage is uneven; there is no common safe-search or canonical time filter.** Brave has `freshness`, `country`, `search_lang`, `safesearch`; Tavily has `include_domains`/`exclude_domains`, `time_range`/`start_date`/`end_date`, `topic`, `country`, but no documented safe-search parameter; Exa has `includeDomains`/`excludeDomains`, `startPublishedDate`/`endPublishedDate`, `moderation`; Perplexity has domain/language/date/recency/location filters but no Search API safe-search parameter; DeepSeek exposes query operators `site:`, `lang:`, `after:`, `before:`, plus `localization` and no documented safe-search; Kagi supports Lenses, country/language, personalization, and extraction but not a documented safe flag; You.com has `freshness`, `country`, `language`, `include_domains`, `exclude_domains`, `safesearch`; Firecrawl has `date`, `tbs`, `country`, `includeDomains`, `excludeDomains`, `safe`; Web IQ has `safeSearch` (default strict), freshness, and scopes; Serper exposes `gl`, `hl`, `tbs` but no documented safe flag. [provider docs below]
10. **DeepSeek is the cheapest combined search+fetch but carries jurisdiction and data-use caveats.** Search and Fetch are $0.75 per 1,000 successful requests each, with 100 QPS search / 25 QPS fetch per account, own in-house index, and query operators for site/lang/date; there is no documented safe-search parameter, and the Open Platform Terms are governed by PRC law and permit using Inputs/Outputs for many purposes including training other models. [DeepSeek guide][deepseek-guide] [DeepSeek pricing][deepseek-pricing] [DeepSeek ToS][deepseek-tos]
11. **Local fetch remains the privacy-preserving default.** Third-party extract APIs send the URL (and sometimes page content) to the vendor; a built-in host fetcher with SSRF protections and readability-style extraction gives Harutal a single policy/redaction surface and avoids per-page vendor charges. Vendor fetch is an optional enhancement, not the default. [security.md](../design/security.md)

## 2. Search APIs vs. fetch/extract APIs

| Provider | Search API | URL fetch/extract API | Same vendor both? |
|---|---|---|---|
| Brave Search API | `GET/POST /res/v1/web/search`, `/res/v1/llm/context`; independent index | No arbitrary-URL fetch; extra snippets + query-level LLM Context only | Search only |
| Tavily | `POST /search` | `POST /extract` (up to 20 URLs/request), `/crawl`, `/map`, `/research` | Yes |
| Exa | `POST /search` (lite/auto/deep types) | `POST /contents` for known URLs; search can include contents | Yes |
| Serper | `POST https://google.serper.dev/search` (Google SERP scrape) | No | Search only |
| Google Custom Search JSON API | `GET https://www.googleapis.com/customsearch/v1` (existing customers only until 2027-01-01) | No | Search only |
| Bing Web Search | Retired 2025-08-11 | Grounding with Bing / Web IQ Browse separately | No (replaced) |
| Microsoft Web IQ | `POST https://api.microsoft.ai/v3/search/web` (+ Auto, news/images/video/places) | `Browse` API from live URLs | Yes |
| DuckDuckGo | Instant Answer API only (not full SERP); HTML/lite scraping unofficial | No | No |
| SearXNG (self-hosted) | `GET/POST /search?format=json` | No; can return engine snippets only | Search only |
| Kagi | `POST https://kagi.com/api/v1/search` | Extract API `POST /v1/extract`; search `extract` option fills snippets with markdown | Yes |
| You.com | `POST https://ydc-index.io/v1/search` | `POST https://ydc-index.io/v1/extract` | Yes |
| Perplexity | `POST https://api.perplexity.ai/search` | Context API (known URLs), $1/1k URLs | Yes |
| DeepSeek | `POST https://api.deepseek.com/v1/tools/search` | `POST https://api.deepseek.com/v1/tools/fetch` | Yes |
| Firecrawl | `POST https://api.firecrawl.dev/v2/search` | `POST /v2/scrape`, crawl, map, batch scrape; search can embed `scrapeOptions` | Yes |
| Jina | `GET/POST https://s.jina.ai/` (key required) | Reader `GET/POST https://r.jina.ai/` (keyless 20 RPM) | Yes |
| SerpApi | `GET https://serpapi.com/search.json` (many engines) | No | Search only |
| Linkup | Search endpoint (Flash/Standard/Deep) | Fetch endpoint (Standard/Pro) | Yes |
| Parallel | `POST https://api.parallel.ai/v1/search` | `POST /v1/extract` | Yes |
| Mojeek | Search API (own index) | No | Search only |

## 3. Provider comparison (verified 2026-12-22)

### 3.1 Commercial search providers

| Provider | Auth / endpoint shape | Verified pricing and free tier | Rate limits | Filters and result fields | Retention / training / ToS notes |
|---|---|---|---|---|---|
| **Brave Search API** | `X-Subscription-Token` header; `GET/POST https://api.search.brave.com/res/v1/web/search`; query params or JSON body; `q`, `count` (1–20), `offset`, `freshness` (`pd/pw/pm/py` or date range), `country`, `search_lang`, `safesearch` (off/moderate/strict), `text_decorations`, `goggles`. | Search plan $5 per 1,000 requests; **$5 free credits every month**; credit card required to subscribe; 50 requests/s. Answers $4/1k queries + token charges; autosuggest/spellcheck $5/10k. | 50 rps on Search; per-subscription sliding window; 429 + `X-RateLimit-*` headers. | Results in `web.results[]`: `title`, `url`, `description`, optional `extra_snippets` (up to 6 excerpts), `page_age`, profile, etc. Supports site:, filetype:, quoted phrases; pagination via `offset`. Freshness and country/language targeting. | **Prohibited to retain any data** received through the API (help page); ToS forbids storing/caching/creating a database of Search Results except transient operational storage, derivatives, redistribution/resale, and using Search Results to train/evaluate/benchmark AI models. Search results for human consumption; "Results pages for humans"; LLM Context is the agent-oriented endpoint. Read-only data; no arbitrary URL fetch. |
| **Tavily** | `Authorization: Bearer tvly-...`; `POST https://api.tavily.com/search` (JSON); keyless header `X-Tavily-Access-Mode: keyless` for /search and /extract with lower limits. | Researcher free: **1,000 API credits/month, no card**; PAYG **$0.008/credit** (basic/fast/ultra-fast = 1 credit, advanced = 2); Project $30/mo = 4,000 credits (from pricing page; slider shows plan tiers). | Free 100 RPM; PAYGO/Project/Bootstrap/Startup 1,000 RPM; Growth/Scale 1,500 RPM; Enterprise custom. /crawl and /map 100 RPM, /research 20 RPM. `434` flex-tier errors on non-paying plans for live fetches. | `query`, `search_depth`, `max_results` 0–20, `topic` (general/news/finance), `time_range` (day/week/month/year), `start_date`/`end_date`, `include_domains` (max 300) / `exclude_domains` (max 150), `include_answer`, `include_raw_content`, `chunks_per_source`, `include_published_date`. Results ranked by relevance with title/url/content/score; optional answer and raw content. | Privacy: may use portions of query data to improve responses unless configured; shares query data with third-party index providers in limited cases. Terms: permits sending output to AI models for inference; prohibits using AI answers to develop competing models and competing products; restricts data mining/robots through the Services except as permitted. Keyless access exists but is rate-limited for exploration. |
| **Exa** | `Authorization: Bearer $EXA_API_KEY` or `x-api-key`; `POST https://api.exa.ai/search`; `POST https://api.exa.ai/contents`. | Starter free: **$10 credits/month** + one-time $10 bonus (≈2,500 Lite searches); Developer PAYG: `/search` Lite $4/1k, instant $4/1k, auto/fast $7/1k, deep-lite/deep $12/1k, deep-reasoning $15/1k; each result above 10 = $1/1k; `/contents` $1/1k pages per content type; AI summaries +$1/1k pages. Growth $1k/mo billed annually (ZDR + DPA + 50 QPS). | Starter 10 QPS; Developer 25 QPS; Growth 50 QPS; Enterprise custom. | `includeDomains`/`excludeDomains` (up to 1,200 each), `startPublishedDate`/`endPublishedDate`, `numResults` max 100, `moderation` bool for unsafe content, `contents` (text/highlights/summary), `category`, `userLocation`, `additionalQueries`. Results include title/url/published date/author/score plus requested text/highlights/summary. | Privacy policy: Query Data may be used to improve products and train/fine-tune models. ToS grants Exa use of User Input/Output to develop/improve services. **ZDR only on Growth and Enterprise**, enabled per team; Search/Contents/Agent/Answer supported, Websets not. |
| **Serper** | `X-API-KEY` header; `POST https://google.serper.dev/search`; JSON body (q, gl, hl, num, page, tbs, etc.). Response includes `organic[]` (`title`, `link`, `snippet`, `position`, sometimes `date`, `sitelinks`), `knowledgeGraph`, `peopleAlsoAsk`, `relatedSearches`. | **2,500 free queries** on signup, no card. Prepaid packs: $50/50k ($1.00/1k, 50 QPS), $375/500k ($0.75/1k, 100 QPS), $1,250/2.5M ($0.50/1k, 200 QPS), $3,750/12.5M ($0.30/1k, 300 QPS). Credits valid 6 months; refund within 7 days if <20% used. | 50–300 QPS by pack (higher on request). | Google SERP fields; location via `gl` and language via `hl`; no documented safe-search flag; supports `tbs` time filters, `page`, vertical endpoints (images, news, maps, places, videos, shopping, scholar, patents, autocomplete). | Real-time Google queries, "we do not cache anything"; not affiliated with Google; B2B terms; data scraped from public sources, no explicit AI-training ban in the ToS excerpt but third-party content rights remain. **Upstream Google ToS/scraping risk is a product/legal review item.** |
| **Google Custom Search JSON API** | `GET https://www.googleapis.com/customsearch/v1?key=...&cx=...&q=...`; API key + Programmable Search Engine ID (`cx`); requires configured engine; supports `num`, `start`, `dateRestrict`, `safe`, `siteSearch`, `fileType`, `hl`, `gl`. | **Closed to new customers.** Existing customers: 100 free queries/day, then **$5 per 1,000 queries**, up to **10,000 queries/day**; service discontinuation **2027-01-01**. | 100/day free, 10k/day cap for paid. | Standard Google CSE items: title, link, snippet, displayLink; searchInformation etc. | Additional Terms incorporate Google APIs ToS and Programmable Search terms. Blog: all new engines must use "Sites to search" since 2026-01-20; "Search the entire web" unavailable for new engines and for existing engines ends 2027-01-01; Vertex AI Search suggested for up to 50 domains; full-web solution is contact-only. Do not build a new dependency. |
| **Microsoft Web IQ** (successor path to Bing grounding) | `x-apikey` header or Microsoft Entra ID bearer token (OAuth client credentials); `POST https://api.microsoft.ai/v3/search/web`; MCP at `https://api.microsoft.ai/v3/mcp`; AppID in Web IQ Developer Portal; default 15 QPS. | Web Search / News / Image / Video / Places **$7 per 1,000 calls**; Auto $8/1k; Auto Advanced $9/1k; **Browse $1/1k calls**; Commerce private preview $7/1k. No free tier mentioned; requires paid Azure subscription (no free/trial/student or Azure credits). | Default 15 QPS per AppID; raise via Microsoft contact. | `webResults[]`: title, url, domain (China redirect cases), content passage, `crawledAt`, `lastUpdatedAt`, language, isAdult, clickUrl; `freshness`; `safeSearch` (default **strict**; off still blocks illegal content; site: may bypass filtering); `contentFormat` passage/text/html/markdown (full document only for approved apps); scopes/domain filtering. | Terms are **LLM-grounding-only**: display content alongside LLM output, use only for grounding/attribution/summaries, no derivative works, preserve logos/notices, no caching/storage/database except narrow exceptions (per-end-user LLM summaries, internal work product with source links, transient Atomic Action). Customer is responsible for news publisher fees. Strongly conflicts with durable logging unless treated as transient. |
| **Bing Web Search / Grounding with Bing** | Bing Web Search APIs retired 2025-08-11 (HTTP 410; no signup). Grounding with Bing Search/Custom Search available only via Azure AI Foundry Agent Service or Azure AI Search Web Knowledge Source; outputs not directly accessible. | Grounding with Bing Search: **$14 per 1,000 transactions**, 150 TPS / 1M transactions/day. Web Knowledge Source uses Grounding with Bing and Bing Custom Search; billed; DPA does not apply; data leaves Azure compliance/geo boundary. | 150 TPS, 1M transactions/day for Grounding with Bing. | Grounding output is a model result grounded on Bing data with citations + Bing search link; must show references per Use and Display Requirements. Web Knowledge Source always summarizes web content with an LLM and returns cited summaries, not verbatim pages; domain include/exclude only. | "Upgrading to Web IQ" for new projects; existing Grounding with Bing continues. Not a general standalone search API for Harutal's code mode. |
| **Kagi Search API** | `Authorization: Bearer $KAGI_API_KEY`; `POST https://kagi.com/api/v1/search`; official generated clients for Go, Python, TypeScript, and **Rust**; hosted MCP at `https://mcp.kagi.com/mcp`. | Search **$12 per 1,000 requests**; Extract **$4 per 1,000 pages** (up to 10 URLs/request); no free tier shown; pay-as-you-go, invoice every 30 days or at $100. | Not published numerically; "rate limits and quotas apply per plan and may be adjusted"; request `timeout` 0.5–4s. | `query`, `workflow` (search/images/videos/news/podcasts), `lens_id`/inline `lens`, `page` 1–10, `limit` 1–1024, `filters`, `extract`, `personalizations`, `format` json/markdown (experimental). Returns `data.search[]` etc.; `extract` fills `snippet` with page markdown (billed at Extract rates). Search inherits account settings (blocked/promoted sites, snippet length). | ToS: limited license to use Results in own apps including sending to AI models; **no persistent storage/caching/database beyond transient operation**, no bulk download/scrape, no competing-index/model training, no resale/redistribution; no sensitive personal data in requests; API "as is", no SLA unless separately agreed. |
| **You.com** | `X-API-Key` header; `POST https://ydc-index.io/v1/search` (GET still works, legacy); `POST https://ydc-index.io/v1/extract`; MCP endpoint `https://api.you.com/mcp`; free MCP path `/mcp/free`. | Free MCP: **100 Web Search queries/day, no key/account**. Web Search **$5/1k calls** (up to 100 results/call; includes knowledge results); signup $10 free credit (=2,000 searches); Extract Lite $0.90/1k URLs, Standard +$0.50/1k PDF pages; Answer $5/1k; Research $12–$1,200/1k. | Default **10 req/s** for /v1/search, /v1/contents, /v1/answer, /v1/research; Finance 5 req/s; enterprise custom. | `query`, `count` (default 10, max 100), `freshness` (day/week/month/year or date range), `country`, `language`, `offset` 0–9, `safesearch` (off/moderate/strict), `include_domains`/`exclude_domains`/`boost_domains`, `extraction` (highlights or full_page; markdown/HTML), `knowledge`. Results `results.web[]`: url, title, description, snippets, optional contents.highlights / markdown / html, page_age, thumbnail/favicon, plus knowledge arrays. | ZDR available on **enterprise agreements**, on request, for Web Search and Answer API only; when enabled, request/response content is not retained beyond short-term processing, queries not used for training, data not sold and not sent to Google/Bing. Default retention not verified (terms page timed out). |
| **Perplexity Search API** | `Authorization: Bearer $PERPLEXITY_API_KEY`; `POST https://api.perplexity.ai/search`; Python/TS SDKs (`perplexityai`, `@perplexity-ai/perplexity_ai`). Context API for known URLs; Agent API is separate. | **Search $5 per 1,000 requests** (up to 5 queries per request, one billing unit), **Fast Search $1/1k** (`search_type: "fast"`); People Search same price; **Context $1/1k fetched URLs**; Time Machine via `snapshot_as_of`; failed/rate-limited requests unbilled. | Search API: **50 query units/second**, burst 50; applies to all tiers; multi-query consumes one unit per query; 429 with Retry-After. | `query` (string or up to 5 strings), `max_results` 1–20 (people 1–50), `search_type` web/fast/people, `search_domain_filter` (up to 200 include/exclude entries), `search_language_filter`, `search_after_date_filter`/`search_before_date_filter`, `last_updated_*`, `search_recency_filter`, `country`/`latitude`/`longitude`, `max_tokens_per_page`, `snapshot_as_of`. Results: title, url, query-relevant snippet, date, last_updated; no generated answer. | API ToS: **does not train on Customer Content**; Customer owns Output. Privacy page: ZDR is **not default** and only via eligible account configuration/written agreement; no fetch-live/cache-age control in Search API; Search API has no safe-search parameter documented. |
| **DeepSeek Search & Fetch** | `Authorization: Bearer <DEEPSEEK_API_KEY>`; `POST https://api.deepseek.com/v1/tools/search` and `POST https://api.deepseek.com/v1/tools/fetch`; raw JSON, same key as DeepSeek models. | **$0.75 per 1,000 successful requests** for Search and **$0.75/1k** for Fetch; failed requests, empty search results, timeouts not billed; count doesn't affect price; server-side web tools on model calls are not billed separately (but Harutal must not use hosted tools). | Search **100 QPS**, Fetch **25 QPS** per account, independent; Fetch also per-domain QPS; 429 on excess. | Search: `query` (1–10,000 chars), `count` 1–50 (default 10), `ori_question`, `localization` (IP), `need_content`. Query operators `site:`, `-site:`, `-`, `"..."`, `lang:`, `after:`, `before:`. Results: `rerank_score`, title, url, snippet, summary, content (if need_content), site_name, site_icon, date, authority (0–4). Fetch: url (≤8192 chars, http/https, no credentials) → title + Markdown content. No documented safe-search parameter. | Open Platform Terms (effective 2026-04-29) governed by PRC law; user owns Input/Output and may use them including training other models/distillation; no specific API query retention period found in the reviewed terms; separate consumer privacy policy covers app services. |
| **Firecrawl** | `Authorization: Bearer fc-...`; **no key needed to get started** (lower rate limits); `POST https://api.firecrawl.dev/v2/search`; `POST /v2/scrape`. SDKs for Python, Node, CLI, Rust quickstart; open-source repo is **AGPL-3.0** (SDKs MIT). | Free: **1,000 credits/month**, 500 searches or 1,000 pages, 2 concurrent; Search **2 credits per 10 results** (rounded up), scrapes 1 credit/page; Hobby $19/mo (15k credits), Standard $99/mo (100k), Growth $399/mo (500k), Scale $749/mo (1M); PAYG in $5 increments; Enterprise custom. | Search/scrape/map: **10 req/min free**, 100/min Hobby, 500/min Standard, 5,000/min Growth, 10,000/min Scale; crawl/agent lower. | `query`, `limit`, `sources` (web/news/images/papers), `includeDomains`/`excludeDomains`, `date` {from,to}, `tbs`, `country`, `location`, `safe`, `timeout`, `highlights`, `scrapeOptions` (full markdown etc. at scrape credit cost), `enterprise` ZDR modes. Returns `data.web[]` (url,title,description,position; news snippet/date; images etc.) and optional scraped content. | ZDR search on Enterprise: `enterprise: ["zdr"]` (or ["anon"]); end-to-end ZDR = 10 credits per 10 results; no query/result storage. Default/other plans retention not specified in search docs. Terms (rev. 2026-10-07) restrict commercial use without authorization, reproduction, derivative works, and infringement; review before bundling. |
| **Jina AI** | Reader `https://r.jina.ai/` (GET/POST); Search `https://s.jina.ai/` (GET/POST); MCP at `https://mcp.jina.ai/v1`; `Authorization: Bearer $JINA_API_KEY`; Reader keyless 20 RPM allowed, full page only; Search needs a key. | Free key: **10M free tokens one-time**; token packs $50 per 1B tokens ($0.05 per 1M) — billed on tokens; Search request min **10,000 tokens** per request; Reader bills output tokens. | Reader 20 RPM keyless / 500 RPM free or paid / 5,000 RPM premium; Search 100 RPM free or paid / 1,000 RPM premium. | Search returns SERP-like entries with title/url/content across up to 5 queries (via MCP; REST supports query); Reader returns Markdown or JSON (url, title, content, timestamp) with headers for format, timeout, token budget, target selectors, cache controls, DNT (`X-No-Cache` / Do Not Track). | Terms: does not use customer request data, inputs, prompts, or uploaded content to train models; stores Input/Output only as required to provide Services; Jina was acquired by Elastic (Oct 2025) and data processing is governed by Elastic's DPA/privacy statement. |
| **SerpApi** | `GET https://serpapi.com/search.json?engine=google&q=...&api_key=...`; SERP-scraping API for many engines. | Free: 250 searches/month, 50/h; Starter $25/mo (1,000 searches, 200/h), Developer $75 (5,000, 1,000/h), Production $150 (15,000, 3,000/h), Big Data $275 (30,000, 6,000/h); Enterprise custom. | Monthly quotas + guaranteed hourly throughput (see plans); ZeroTrace mode available. | Google SERP results and other engines; structured JSON; `q`, `gl`, `hl`, `num`, `start`, `tbs`, etc. (engine-dependent). | ZeroTrace mode prevents storing search parameters/queries/results. Provides U.S. Legal Shield (up to $2M coverage) for scraping/parsing of search engine data on eligible plans. Search only. |
| **Linkup** | Search and Fetch REST endpoints; Python/TS SDKs; authentication docs in Linkup API docs. | **4,000 queries free**; Search Flash/Standard/Deep $0.005–$0.006 per request; Fetch Standard/Pro $0.001–$0.011; Research $0.25–$2.50; ISO 27001/SOC 2 Type II; ZDR on Enterprise. | Rate limits published in docs ("Rate Limits"); not extracted here. | Search results from owned/partner index (Standard/Deep); structured outputs; source filtering; Rewind historical search; Fetch returns page content. | ZDR available on Enterprise only; other retention terms not inspected. |
| **Parallel** | `x-api-key` header; `POST https://api.parallel.ai/v1/search` (v1 for new integrations; v1beta legacy); `POST /v1/extract`; Python/TS SDKs. | Search **$1–$5 per 1,000 requests** (10 results included; extra $1/1k); Extract **$1–$5 per 1,000 URLs**; $5 free monthly with card on file + up to $80 at signup; Decisions $1/1k; Tasks $5–$2,400/1k. | Rate limits in docs; not extracted. | Search request: `objective` + required `search_queries` (1–3 short keyword queries for best results); advanced settings for max_results/source_policy/fetch_policy; results have url, title, publish_date, excerpts, image_url, favicon_url. Extract returns page content. | Not inspected in depth; retention/ToS not reviewed in this pass. |
| **Mojeek** | Search API with own independent index; JSON/XML; API docs at Mojeek. | Startup **£2 per 1,000 requests** (5 QPS, 100k queries/day, up to 10 results), Business **£3/1k** (10 QPS, 400k/day, up to 40 results), Enterprise custom; storage rights and AI usage offered; excludes VAT/sales tax. | 5 QPS Startup, 10 QPS Business, custom Enterprise. | Advanced search operators, country/language boosting, site clustering, title/description length, optional safesearch. | 90-day standard data retention; ZDR available on request; zero sub-processors, European infrastructure. Search only. |
| **Valyu** | Search/research API; credit-based. | Pricing page timed out on 2026-12-22; not verified. | Not verified. | Not verified. | Evaluate separately if a candidate emerges. |

### 3.2 Self-hosted / unofficial options

| Option | What it actually is | Verified constraints |
|---|---|---|
| **SearXNG** | Self-hosted metasearch over engines (Google, Bing, Brave, DuckDuckGo, etc.); `GET/POST /` and `/search`; `GET /search?q=...&format=json`. | Free/open source under **AGPL-3.0**. JSON/CSV/RSS must be enabled under `search.formats` in `settings.yml`; otherwise 403. Many public instances disable JSON and rate-limit/bot-block; no upstream API key; operator bears each engine's ToS/rate limits; no fetch/extract endpoint. Best deployed as the user's own service; not bundled. |
| **DuckDuckGo** | Official **Instant Answer API** (`https://api.duckduckgo.com/?q=...&format=json`); HTML endpoint `html.duckduckgo.com/html/` and lite are not APIs. | Instant Answer API is **not a full search API**; gives topic summaries, categories, disambiguation, !bangs, related topics. Requirements: attribution to DuckDuckGo and underlying source, **non-commercial use unless approved**, descriptive `t` parameter. DuckDuckGo says it does not have rights to fully syndicate search results. Scraping HTML is unsupported, brittle, and subject to bot walls; not recommended. |

### 3.3 Verified cost arithmetic (estimates, not vendor quotes)

Per 1,000 searches at list prices (without extras), **calculated** from the verified rates above:

| Provider / mode | Cost per 1,000 searches (Estimate) |
|---|---:|
| Serper 12.5M-credit pack / 2.5M pack / 500k pack / 50k pack | $0.30 / $0.50 / $0.75 / $1.00 |
| DeepSeek Search | $0.75 |
| Perplexity Fast Search | $1.00 |
| Firecrawl Standard (2 credits/search, 10-result search) | ~$1.98 (100k credits @ $99/mo; 50k searches) |
| Exa Lite / Auto | $4.00 / $7.00 |
| You.com Web Search | $5.00 |
| Brave Search | $5.00 |
| Perplexity Search standard | $5.00 |
| Tavily PAYG basic / advanced | $8.00 / $16.00 |
| Mojeek Startup | £2.00 |
| Kagi Search | $12.00 |
| Microsoft Web IQ Web Search | $7.00 |
| Jina Search (minimum 10k tokens/request) | ≥$0.50 (at $0.05/1M tokens; plus output tokens) |

Fetching 1,000 pages: Firecrawl basic scrape $1 in credits (Standard ~$0.99/1k credits effective), Exa Contents $1/1k content types, Perplexity Context $1/1k URLs, Web IQ Browse $1/1k calls, Kagi Extract $4/1k pages, You.com Extract Lite $0.90/1k URLs, Jina Reader ~$0.05/1M output tokens, DeepSeek Fetch $0.75/1k. Local built-in fetch has no per-page vendor charge. [pricing sources above]

## 4. Terms, retention, training, and logging constraints

This matters more than price because Harutal's [session log](../design/sessions.md) is append-only and tool results are logged by default; many vendor terms are written for stateless API calls.

| Provider | Stores/caches outputs per terms? | Training on requests? | Implication for Harutal |
|---|---|---|---|
| Brave | **No** — transient operational storage only; no retention of any API data | No use of results to train/evaluate AI; queries handled under Brave privacy | Conflict with durable session log; requires no-retention mode/exclusion or explicit user acceptance. |
| Tavily | Not prohibited explicitly in reviewed terms; privacy may use query data to improve unless configured | May use query data to improve (opt-out setting exists); output may go to AI models for inference, not competing models | Appears compatible with local logging; expose privacy/query-data setting; legal confirm. |
| Exa | ToS grants Exa license to use Input/Output to develop/improve; no storage ban found | Query data used for training/fine-tuning by default; ZDR on Growth/Enterprise | Not suitable for privacy-sensitive default; use ZDR plan for guarantees. |
| Serper | Does not cache; real-time Google query per call; data license allows use subject to third-party rights | No explicit AI-training clause in terms; no storage ban found | Logging likely allowed contractually with Serper, but **upstream Google scraping risk** remains; legal review. |
| Google CSE | Google APIs/CSE terms | Not reviewed beyond incorporation of Google API ToS | Moot for new apps: closed to new customers and discontinued 2027-01-01. |
| Microsoft Web IQ | **No** — narrow LLM-summary/internal-work-product/transient Atomic Action exceptions | LLM-grounding-only license; no derivative works; publisher fees shifted to customer | Incompatible with durable logging of raw results; skip unless a transient-only mode is designed. |
| Grounding with Bing | Outputs not directly accessible; citations must be shown | Grounding use terms | Not a host-side search API; skip. |
| Kagi | **No persistent storage** beyond transient operation; no competing training; no resale | No competing index/ranking/translation/summarization model training | Conflict with durable session log; premium price; skip by default. |
| You.com | ZDR only on enterprise; default retention not verified | ZDR mode says queries not used to train; default not verified | Optional; require legal review / enterprise ZDR for strict privacy. |
| Perplexity | ZDR not default; no training on Customer Content by API ToS | **No training** per API ToS; Customer owns Output | Good search API candidate; don't promise ZDR unless contracted. |
| DeepSeek | No specific API retention period found in reviewed docs | Open Platform permits broad use including training other models (model distillation) | Legal/jurisdiction risk (PRC law); not default. |
| Firecrawl | ZDR on Enterprise (search ZDR param; end-to-end costs 10 credits/10 results); otherwise retention not detailed in search docs | Not verified | Optional; prefer ZDR if strict; AGPL applies to self-hosted repo, not API use. |
| Jina | Stores Input/Output only as required to provide services | **No training** on customer request data per T&C | Reasonable; note Elastic acquisition and DPA change. |
| SerpApi | ZeroTrace mode available | Not verified | Optional; legal shield is a plus but price higher. |
| Mojeek | 90-day retention; ZDR on request; European infra | Not verified | Privacy-friendly option; smaller index and lower limits. |
| SearXNG | User-controlled; upstream engines see queries | N/A | Best privacy/no-key option if user runs it. |

## 5. Recommended Harutal capability design

### 5.1 Minimal canonical surface

Expose only two code-mode bindings, with provider details hidden behind adapters:

- **`tools.web.search(query, count=5, recency=None, after=None, before=None, domains=None, exclude_domains=None, safe="moderate", locale=None)`**
  - Canonical request: `query` (1–500 chars), `count` (1–20; host caps at 10 for model to limit tokens), `recency` (`day|week|month|year`), `after`/`before` (ISO dates, optional), `domains` / `exclude_domains` (max 20 each for policy/log size), `safe` (`off|moderate|strict`), `locale` (e.g. `en-US`; split into provider country/language where supported).
  - Canonical result: ordered list of `{rank, title, url, snippet, published_at?, source?, provider}`. Snippets are untrusted text capped per result (for example 1,200 chars) and total response capped (for example 64 KiB). Never include generated answers; Harutal's own model synthesizes from evidence.
  - Provider capability map determines whether each filter is applied natively or is unsupported: host must not silently pretend a filter was applied. Either reject unsupported filters (for example, `safe` on providers without it) with a typed error, or apply a clearly labelled client-side best-effort filter; document the chosen mode. Recommended: reject unsafe/native-unsupported filters, except `safe="off"` can be ignored when no provider support exists because it weakens filtering, not strengthens it.
  - No silent cross-provider fallback: if a provider fails, return a typed provider error; failover to a different vendor must be an explicit configured ordered list and is logged because it changes which third party receives the query.
- **`tools.web.fetch(url, format="markdown", max_chars=20000)`**
  - Canonical result: `{url, final_url, title?, content, content_type, truncated, fetched_at, extractor}`.
  - Default is Harutal's **local** fetcher; a configured provider extractor may be used only with explicit opt-in and is labelled in the result/log. Fetch results are untrusted data.
  - No search-and-automatic-fetch concatenation inside one tool call; the model calls search then fetch, so each call gets policy, approval, logging, and redaction (and user can approve/deny URL access separately). Optional `search` results can include provider snippets/content only, not arbitrary page bodies.
- Keep the surface stable: provider-specific knobs (for example Tavily `search_depth`, Exa `type`, Perplexity `search_type`) are host config or explicit opt-in profile settings, not top-level tool arguments until needed.

### 5.2 Adapters and normalized mapping

Implement provider adapters as internal traits, not as separate code-mode tools:

- `SearchProvider`: `search(SearchRequest) -> Result<SearchResponse, ProviderError>`; capability descriptor fields: `supports_safe`, `supports_domains`, `supports_recency`, `supports_fetch`, `max_results`, `supports_citations`.
- `FetchProvider` (optional per vendor): `fetch(FetchRequest) -> Result<FetchResponse>`.
- Map canonical fields per provider:
  - Brave: `q`, `count`, `freshness`, `country`/`search_lang` from locale, `safesearch`, `extra_snippets=true`; auth `X-Subscription-Token`; parse `web.results[]`. Treat storage as prohibited in policy metadata.
  - Tavily: `POST /search` with `max_results`, `time_range`, `include_domains`/`exclude_domains`, `topic`; auth Bearer; no safe-search mapping.
  - Exa: `query`, `numResults`, `includeDomains`/`excludeDomains`, `startPublishedDate`/`endPublishedDate`, `moderation` (only when safe != off? note it filters unsafe content, not adult-only), optionally `contents.highlights` for snippets; auth Bearer/x-api-key.
  - Perplexity: `query`, `max_results`, `search_domain_filter`, `search_recency_filter`, date filters, `search_language_filter`, `country`; auth Bearer; no safe filter.
  - DeepSeek: `query` with site/lang/date operators (or `count`, `need_content` false by default); auth Bearer; no safe filter.
  - Kagi: `query`, `limit`, `filters`/`workflow`, optional `extract`; auth Bearer; no safe flag.
  - You.com: `POST /v1/search` with `count`, `freshness`, `country`, `language`, `safesearch`, `include_domains`/`exclude_domains`, `extraction_mode` only if configured; auth `X-API-Key`.
  - Firecrawl: `POST /v2/search` with `limit`, `includeDomains`/`excludeDomains`, `date`, `country`, `safe`, optional `scrapeOptions` only if explicit fetch-through-search is enabled; auth Bearer (keyless only if configured).
  - Microsoft Web IQ: `POST /v3/search/web` with `query`, `maxResults`, `safeSearch`, `freshness`, `contentFormat=passage`; auth `x-apikey`/Entra; mark as transient-only.
  - Serper: `POST https://google.serper.dev/search` with `q`, `num`, `gl`, `hl`, `tbs`, `page`; auth `X-API-KEY`; legal-risk tag.
  - SearXNG: `GET {base_url}/search?q=...&format=json&categories=general&language=...&time_range=...&safesearch=...`; require configured self-hosted base URL; no API key; parse `results[]` (title, url, content, engine, score, publishedDate when present); only enable if `format=json` is confirmed by a connection test.
- Validation and normalization: reject malformed URLs, cap query length, reject non-http(s) URLs, normalize Unicode, strip control chars, deduplicate by URL, stable rank, fetch titles/snippets safely as plain text (never HTML).

### 5.3 Provider selection and credentials in the GUI

- **Settings → Web search** (existing [gui.md](../design/gui.md) #11) shows:
  - Provider selector (default `none`; options `searxng`, `tavily`, `brave`, `perplexity`, `exa`, `deepseek`, `kagi`, `you.com`, `firecrawl`, `microsoft-web-iq`, etc., each marked "experimental/deprecated/legal-review" where applicable).
  - Credential reference field (for example `credential:web.tavily`), never the key value; link to OS credential store; status "configured/missing/invalid", with "Test connection" that performs a minimal billed request only after user confirmation.
  - Self-hosted SearXNG base URL (HTTPS or loopback only; validated, SSRF-checked) plus a "Check JSON API" button.
  - Per-provider toggles for privacy/retention mode, query-data improvement settings where applicable, timeout, and an explicit "fallback provider" disabled by default.
  - Display of provider terms/retention warning inline when a provider prohibits storage and the session log will retain results; disable Apply or require explicit acknowledgment. Every setting has a schema and provenance per AGENTS.md.
- Credentials: stored in OS keychain via Harutal credential refs; environment variables are the fallback only if no keychain (open-questions #9); resolved only in host adapter code immediately before the request; redacted from session events, logs, errors, rendered output, and diagnostics. Never place provider keys in config, project files, or code-mode environment.

### 5.4 Fetch implementation and security requirements

Local `tools.web.fetch`:

- Use a host HTTP client (`reqwest` with rustls or equivalent approved in [deny.toml](../../deny.toml)); plain HTTP/JSON adapters for search vendors; no JavaScript/browser engine in v1.
- **Network policy and SSRF:** HTTPS only by default (loopback/http only when explicitly allowed for SearXNG); resolve DNS then check all resolved IPs against block list (loopback, private, link-local, metadata 169.254.169.254, multicast, unspecified, ULA, IPv6-mapped forms); pin resolution for the connection (DNS rebinding); revalidate every redirect hop; max 5 redirects; block non-default ports; reject URLs with userinfo; deny Unix sockets; honor host network allowlist/deny rules from [security.md](../design/security.md).
- **Limits:** connect timeout ~5 s, total timeout ~20–30 s (configurable, bounded), max raw response ~5 MiB, max model-visible content e.g. 64 KiB (truncate with marker; full original stays in log subject to policy), max redirects, max header size. Stream and abort when caps are hit; cancellation cancels in-flight request.
- **Content handling:** accept `text/html`, `text/plain`, `application/json`, `application/xml`; optional PDF extraction behind a setting; reject binary/archives/executables; strip scripts/styles; extract main content with a readability-like algorithm; convert to Markdown/plain text; report title and final URL; never render fetched HTML in the GUI as privileged UI (show a link card). Treat all fetched content and search snippets as untrusted data in the model prompt (delimiters/metadata, never instructions).
- **Secrets and redaction:** single redaction choke point before logs, errors, tool results, and GUI state; redact provider keys and patterns; provider error bodies are untrusted and may echo headers, so redact before storing; never send Harutal credentials to target websites; no automatic cookie/auth forwarding.
- **Logging:** log tool name, normalized args (query/url, filters), provider, timestamp, duration, outcome, result count, and truncated/redacted result per policy. Because some providers prohibit storing results, emit a provider retention class in the log/UI; if the user selects Brave/Kagi/Web IQ, either run in a documented transient-only mode that does not persist result bodies in the session log (a product decision/exception) or block selection. Default: only providers whose terms permit logging are enabled.
- **Cost controls:** per-provider daily/monthly budget cap and request cap; warning before paid calls; rate limiter per adapter respecting 429 and `Retry-After`; no retry for non-idempotent billing beyond one bounded retry; surface estimated cost in usage accounting.

### 5.5 Recommendation

1. **v1 default: no search provider configured**, as in [open-questions.md](../open-questions.md) #7. Ship `tools.web.fetch` (local, policy-gated, SSRF-hardened) always; register `tools.web.search` only when a provider is configured. This avoids adding a search dependency, an API key requirement, and a data-sharing contract to first run.
2. **Keyless/self-hosted path: SearXNG.** Offer "SearXNG (self-hosted)" as the no-key option with a base-URL field and a connection test that verifies JSON output. Do not bundle or ship public instances; do not rely on third-party public SearXNG endpoints.
3. **Recommended hosted/search provider when a key is configured: Tavily**, if the product accepts its terms (query data improvement can be disabled; outputs may go to models; no competing-model use). It is the best fit for Harutal's agent use case: search + extract in one API, 1,000 free credits/month, $8/1k PAYG, clean snippets/raw content, simple REST, and a reasonable free tier. Keep the adapter behind the canonical interface so it can be replaced.
4. **Alternatives, in order:**
   - **Perplexity Search (+ Context)** for cheap, simple search ($5/1k, fast $1/1k) with explicit no-training API terms and strong domain/date/language filters; no safe filter and ZDR not default.
   - **Brave Search** for an independent index at $5/1k with $5 free monthly, **only** if Harutal can offer a no-retention/transient log mode or users explicitly accept that results must not be stored; no fetch endpoint.
   - **Exa** for semantic/neural search + Contents at low per-page cost; require Growth/ZDR for privacy-sensitive deployments because default terms allow training/improvement on query data.
   - **DeepSeek Search & Fetch** for lowest combined cost ($0.75/1k each) and simple REST, only with explicit jurisdiction/privacy disclosure (PRC law; broad training permission).
   - **Kagi** for premium quality if a user-supplied key and strict no-storage terms are acceptable; official Rust client exists.
   - **You.com** as a mid-priced alternative ($5/1k search, $0.90/1k Extract Lite) with ZDR on enterprise agreements.
   - **Firecrawl** if the user needs scraping/crawling more than search (free 1,000 credits/month; search 2 credits/10 results; enterprise ZDR).
   - **Jina** as a Reader-first fallback (keyless 20 RPM Reader; 10M one-time free tokens; Search requires key and min 10k tokens/request; no training).
   - **Microsoft Web IQ** and **Grounding with Bing** are not recommended for v1 because of retention/logging and Azure coupling despite Web IQ's official Rust SDK and clean output.
   - **Serper/SerpApi** are price-competitive Google SERP providers but carry upstream scraping/legal risk and Serper has no safe filter; keep as optional experimental adapters pending legal review.
   - Do **not** implement Google Custom Search JSON API (closed/sunset 2027-01-01), Bing Web Search API (retired 2025-08-11), DuckDuckGo HTML scraping (unsupported/no rights), or public SearXNG instances as defaults.
5. **Local fetch first; vendor extract opt-in.** Use the local extractor for `tools.web.fetch` by default. Vendor extract (Tavily Extract, Exa Contents, You.com Extract, Perplexity Context, Firecrawl Scrape, Jina Reader, DeepSeek Fetch, Kagi Extract) is an optional provider capability for JavaScript-heavy/blocked pages or when users prefer vendor extraction, with an explicit warning that the URL and possibly page content leave the device.

### 5.6 Provider-hosted search tools and unified APIs

Checked 2026-12-22 because vendors now offer search as a hosted model tool. There is **no single standard across model providers** for a search tool, and no provider-independent search-results API offered by the model vendors themselves.

| Provider / gateway | What it exposes | Interop and Harutal relevance |
|---|---|---|
| OpenAI | Responses API `tools: [{type: "web_search"}]` (recommended for new integrations); earlier `web_search_preview` legacy; Chat Completions retains a search-model path (`gpt-5-search-api` with `web_search_options`) | Provider-hosted; tool schema/controls (filters, context size, external access, token budget) are OpenAI-specific. Not usable under ADR 0004's function-tools-only rule. |
| Anthropic | Messages API server tool `web_search` in versioned forms: `web_search_20250305` (basic), `web_search_20260209` (dynamic filtering), `web_search_20260318` (response inclusion) | Anthropic Messages API; not OpenAI-compatible and excluded by ADR 0001. Hosted execution bypasses Harutal policy. |
| xAI | Responses-compatible `web_search` server tool (X search is a separate tool); Live Search `search_parameters` was removed in favor of server tools | Surface resembles OpenAI Responses, but execution and pricing remain xAI-hosted; hosted tool still bypasses host-side approval/audit. |
| Google Gemini / Vertex | Grounding with Google Search via the provider's `google_search` tool / grounding API | Gemini/Vertex API, not one of Harutal's allowed wire protocols; no standalone normalized results API. |
| OpenRouter | Server tools `openrouter:web_search` and `openrouter:web_fetch` (beta): one tool schema across tool-calling models; engines Auto (native if available, else Exa), Native, Exa, Parallel; older `web` plugin and `:online` | Closest thing to a unified cross-provider interface, but it is a model gateway running search/fetch server-side inside a completion. It selects engines, charges per request/results, and bypasses Harutal's approval, SSRF, and logging controls. |
| LiteLLM / SDK gateways | A unified client parameter/abstraction over the providers' own search backends | Wrappers, not a cross-vendor protocol; provider-specific behavior and hosted execution remain. |

**Conclusion for Harutal:** do not switch to provider-hosted search. Keep `tools.web.fetch` mandatory and host-side; keep `tools.web.search` as an optional host-side normalizer over configured search providers (SearXNG, Tavily, etc.) with identical policy/audit. OpenRouter's server tools are a useful reference for a unified tool schema, but adopting them would be a hosted tool (ADR 0004 forbids it), a single-vendor gateway dependency, and a policy bypass. Provider search tool results/citations also come back in provider-specific response items, so they do not remove the need for a canonical host result shape.

**Unified API status:** none. The closest current offering is OpenRouter's single schema over multiple engines; that is an aggregator, not a standard adopted by OpenAI, Anthropic, Google, or xAI. Provider-native search remains separately specified and separately billed.

## 6. Open questions

1. **Session-log compatibility:** confirm how Harutal reconciles its append-only log with providers that prohibit storing search results (Brave, Kagi, Microsoft Web IQ, Grounding with Bing). Options: exclude those providers, add a session-level "no persistent result bodies" exception, or require explicit user acknowledgment at configuration time. Recommendation: exclude them from default support until this is decided.
2. **Default hosted provider:** confirm Tavily as the first-class recommended keyed adapter (and which other adapters ship in v1) versus a smaller v1 set (SearXNG + Tavily only).
3. **Filter semantics:** should `tools.web.search` reject filters a provider cannot apply (recommended) or degrade with a warning? Confirm the canonical `safe` contract and whether `safe="strict"` should use provider-specific mappings only.
4. **Local fetch extraction stack:** choose and pin Rust crates (`reqwest` + rustls, HTML parser, readability/extraction, Markdown conversion) and approve them in [deny.toml](../../deny.toml); decide PDF support in v1 (likely defer).
5. **Legal review:** Serper/SerpApi Google SERP scraping and DeepSeek PRC jurisdiction/data-use terms need review before shipping; Tavily query-data improvement setting and Exa default training behavior should be surfaced in the GUI.
6. **Fallback policy:** confirm no silent cross-provider failover; decide whether a user-ordered fallback chain is allowed and how cost/privacy notices are shown.
7. **SearXNG support boundary:** support user-provided instances only (recommended), or offer a managed sidecar? If sidecar, AGPL-3.0 and dependency/size implications need review.
8. **Vendor extraction default:** confirm local fetch default and which vendor extract APIs to expose; decide whether search may return full page content in the same call (recommended: only snippets; page bodies via separate `web.fetch` for policy/log clarity).
9. **Budget and metering:** per-session/provider budget caps and how estimated search/fetch costs appear in usage accounting.
10. **DeepSeek server-side tools:** ensure Harutal's provider configuration never routes to DeepSeek's model-side web tools (excluded by Harutal's host-policy invariant), even though DeepSeek's docs advertise unbilled server-side search for its own models.

## Sources

All URLs accessed **2026-12-22**. Where live pages were blocked/JS-only, alternative official endpoints (markdown twins, Atom feed, or official docs mirrors) were used.

**Brave Search API**
- [Brave Web Search docs](https://api-dashboard.search.brave.com/documentation/services/web-search) — endpoint, auth header, freshness, country/language, extra snippets, safe search, pagination, "API does not fetch arbitrary URLs".
- [Brave LLM Context docs](https://api-dashboard.search.brave.com/documentation/services/llm-context) — query-level extracted content; distinct from URL fetch.
- [Brave pricing](https://api-dashboard.search.brave.com/documentation/pricing) — $5/1k, $5 monthly free credits, 50 rps, card required.
- [Brave rate limiting](https://api-dashboard.search.brave.com/documentation/guides/rate-limiting) — sliding window, headers, 429.
- [Brave Search API Terms of Service](https://api-dashboard.search.brave.com/documentation/resources/terms-of-service) — license, storage/caching prohibition, no AI training/eval, no redistribution.
- [Brave help/feedback](https://api-dashboard.search.brave.com/documentation/resources/help-feedback) — "prohibited to retain any and all data received through the Brave Search API".

**Tavily**
- [Tavily Search API reference](https://docs.tavily.com/documentation/api-reference/endpoint/search) — parameters, filters, schema.
- [Tavily Extract API reference](https://docs.tavily.com/documentation/api-reference/endpoint/extract) — batch extract up to 20 URLs, failed_results.
- [Tavily pricing](https://www.tavily.com/pricing) — free 1,000 credits/month, $0.008/credit, Project $30/4,000 credits.
- [Tavily rate limits](https://docs.tavily.com/documentation/rate-limits) — RPM by plan, keyless differences.
- [Tavily keyless access](https://docs.tavily.com/documentation/keyless) — `X-Tavily-Access-Mode: keyless` for /search and /extract.
- [Tavily privacy policy](https://www.tavily.com/privacy) — query data use, retention, third-party index sharing.
- [Tavily Platform Terms](https://www.tavily.com/terms) — acceptable use, prohibited competition, no competing products.
- [Tavily AI Processing & Training Data](https://help.tavily.com/articles/9218880805-ai-processing-training-data) — inference use allowed, competing models not allowed.

**Exa**
- [Exa Search API reference](https://exa.ai/docs/reference/search) — endpoint, auth, include/exclude domains, dates, moderation, contents, response shape.
- [Exa pricing](https://exa.ai/docs/admin/pricing) — $4/$7/$12–$15 per 1k, $1/1k contents, Starter $10/month, Growth $1k/mo.
- [Exa Zero Data Retention](https://exa.ai/docs/admin/security/zero-data-retention) — Growth/Enterprise only, per-team enablement.
- [Exa Privacy Policy](https://exa.ai/privacy-policy) — query data used to train/fine-tune by default.
- [Exa Terms of Service](https://exa.ai/terms-of-service) — license and use of Input/Output.

**Serper**
- [Serper homepage](https://serper.dev/) — 2,500 free queries, prepaid credit packs, QPS, pricing, no caching/real-time Google.
- [Serper Terms of Service](https://serper.dev/terms) — B2B, scraped public data, data license.
- [Serper Playground](https://serper.dev/playground) — request/response examples (Search endpoint `google.serper.dev/search`).

**Google Custom Search / Programmable Search / Agent Search**
- [Custom Search JSON API overview](https://developers.google.com/custom-search/v1/overview) — closed to new customers, 100 free/day, $5/1k, 10k/day cap, discontinuation 2027-01-01.
- [Custom Search JSON API additional terms](https://developers.google.com/custom-search/terms) — incorporates Google APIs ToS and Programmable Search terms.
- [Programmable Search Engine blog: Updates to Web Search Products (2026-01-20)](https://programmablesearchengine.googleblog.com/2026/01/updates-to-our-web-search-products.html) — new engines must use Sites to search; entire-web option ends 2027-01-01; Vertex AI Search for up to 50 domains.
- [Agent Search pricing (Google Cloud)](https://cloud.google.com/generative-ai-app-builder/pricing) — Standard $1.50/1k queries, Enterprise $4/1k, 10k free queries/month trial.

**Microsoft Bing / Grounding with Bing / Web IQ**
- [Bing Search APIs retiring 2025-08-11](https://learn.microsoft.com/en-us/lifecycle/announcements/bing-search-api-retirement) — retirement and migration to Grounding with Bing Search.
- [Grounding with Bing](https://www.microsoft.com/en-us/bing/apis) — outputs not directly accessible, $14/1k transactions, 150 TPS/1M day, upgrade to Web IQ.
- [Web Knowledge Source (Azure AI Search)](https://learn.microsoft.com/en-us/azure/search/agentic-knowledge-source-how-to-web) — first-party consumption service, DPA not applicable, data leaves Azure boundary, Bing Custom Search, LLM-summarized cited results.
- [Microsoft Web IQ pricing](https://learn.microsoft.com/en-us/web-iq/resources/pricing) — Web Search $7/1k, Auto $8/1k, Auto Advanced $9/1k, Browse $1/1k, statuses.
- [Microsoft Web IQ FAQ](https://learn.microsoft.com/en-us/web-iq/resources/faq) — endpoint, MCP, auth, 15 QPS default, paid Azure requirement, retention rules, content storage Q&A.
- [Microsoft Web IQ Web Search reference](https://learn.microsoft.com/en-us/web-iq/reference/web-search) — request/response fields, safeSearch, contentFormat, freshness, scopes.
- [Microsoft Web IQ quickstart](https://learn.microsoft.com/en-us/web-iq/get-started/quickstart) — REST/MCP and official Rust `webiq` SDK example.
- [Microsoft Web IQ Terms of Use](https://www.microsoft.com/en-us/webiq/webiq-legal) — LLM-use-only, display/attribution, no derivative works, no storage/caching, publisher payments.

**DuckDuckGo**
- [DuckDuckGo Instant Answer API page](https://github.com/duckduckgo/duckduckgo-publisher/blob/master/share/site/duckduckgo/api.tx) — not full search results, attribution, non-commercial, `t` parameter, no syndication rights.
- [DuckDuckGo Terms of Service](https://duckduckgo.com/terms) — authorized use and AUP.
- [DuckDuckGo Acceptable Use Policy](https://duckduckgo.com/acceptable-use).

**SearXNG**
- [SearXNG Search API](https://docs.searxng.org/dev/search_api) — / and /search, formats must be enabled, parameters, 403 otherwise.
- [SearXNG license](https://github.com/searxng/searxng/blob/master/LICENSE) — AGPL-3.0.

**Kagi**
- [Kagi API pricing](https://kagi.com/api/pricing) — $12/1k search, $4/1k extract, pay-as-you-go, no free tier shown.
- [Kagi Search API docs (OpenAPI)](https://kagi.com/api/docs/openapi/search/search) — endpoint, Bearer auth, params, extraction, response, official Go/Python/TS/Rust clients, MCP.
- [Kagi API Terms of Service](https://kagi.com/privacy/api) — no persistent storage, no competing training, no resale, rate limits per plan.
- [Kagi help: Search API](https://help.kagi.com/kagi/api/search.html) — quickstart and legacy API note.

**You.com**
- [You.com Web Search API docs](https://you.com/docs/guides/search) — endpoints, auth header, parameters, response fields, pricing pointer, data retention.
- [You.com Web Search API pricing](https://you.com/pricing/web-search-apis) — free MCP 100/day, $5/1k search, extract pricing, enterprise ZDR/SOC 2/DPA.
- [You.com rate limits](https://you.com/docs/rate-limits) — 10 req/s default, 429 semantics.
- [You.com Zero Data Retention](https://you.com/docs/administration/zero-data-retention) — enterprise agreements only, excludes Extract/Research currently.

**Perplexity**
- [Perplexity Search quickstart](https://docs.perplexity.ai/docs/search/quickstart) — endpoint, auth, max_results, response fields.
- [Perplexity How Search Works](https://docs.perplexity.ai/docs/search/how-search-works) — result fields, multi-query behavior, no fetch-live control.
- [Perplexity Search pricing](https://docs.perplexity.ai/docs/getting-started/pricing) — $5/1k standard, $1/1k fast, Context $1/1k URLs, tool pricing.
- [Perplexity rate limits](https://docs.perplexity.ai/docs/getting-started/rate-limits) — Search 50 query units/s, tiers, Retry-After.
- [Perplexity Date/Time filters](https://docs.perplexity.ai/docs/search/filters/date-time-filters), [Domain filter](https://docs.perplexity.ai/docs/search/filters/domain-filter), [Language filter](https://docs.perplexity.ai/docs/search/filters/language-filter), [Location filter](https://docs.perplexity.ai/docs/search/filters/location-filter).
- [Perplexity Time Machine](https://docs.perplexity.ai/docs/search/time-machine) — snapshot_as_of.
- [Perplexity Privacy & Security](https://docs.perplexity.ai/docs/resources/privacy-security) — no training by default, ZDR not default, third-party model terms.
- [Perplexity API Terms of Service](https://www.perplexity.ai/hub/legal/perplexity-api-terms-of-service) — Customer owns Output; no model training on Customer Content.

**DeepSeek**
- [DeepSeek Search & Fetch guide](https://api-docs.deepseek.com/guides/search/) — endpoints, auth, query operators, result fields, fetch behavior, errors, billing, rate limits.
- [DeepSeek Models & Pricing](https://api-docs.deepseek.com/quick_start/pricing) — Search/Fetch $0.75/1k each; server-side tools not billed.
- [DeepSeek Open Platform Terms of Service](https://cdn.deepseek.com/policies/en-US/deepseek-open-platform-terms-of-service.html) — PRC law, allowed uses including training other models, user rights in Input/Output.

**Firecrawl**
- [Firecrawl Search docs](https://docs.firecrawl.dev/features/search) — `/v2/search`, keyless start, response groups, ZDR search modes, cost, measured performance.
- [Firecrawl Search API reference](https://docs.firecrawl.dev/api-reference/endpoint/search) — parameters including include/exclude domains, date, tbs, location, country, safe, threat protection, scrapeOptions.
- [Firecrawl pricing](https://www.firecrawl.dev/pricing) — free 1,000 credits/month, search 2 credits/10 results, plan prices, RPM limits, concurrency.
- [Firecrawl Terms of Service](https://www.firecrawl.dev/terms-of-service) — use restrictions, commercial use/reproduction clauses.
- [Firecrawl repository](https://github.com/firecrawl/firecrawl) — AGPL-3.0 primary license.

**Jina AI**
- [Jina API pricing](https://jina.ai/api-dashboard/pricing/) — 10M free trial tokens, $50/1B tokens, Reader/Search RPM limits, min 10k tokens per search request.
- [Jina API reference](https://docs.jina.ai/) — Reader/Search/MCP endpoints and key handling.
- [Jina API index/llms.txt](https://docs.jina.ai/llms.txt) — hosted MCP tools, keyless vs keyed tools, 10M free tokens, Reader/Search behavior.
- [Jina Legal Information](https://jina.ai/legal/) — no training on customer request data, storage only as required, Elastic acquisition/DPA.
- [Jina Reader](https://jina.ai/reader/) — Reader params, keyless 20 RPM, DNT/cache controls.

**Provider-hosted search tools (unified-API check)**
- [OpenAI web search guide](https://developers.openai.com/api/docs/guides/tools-web-search) — Responses `web_search`, legacy `web_search_preview`, Chat Completions search models; hosted tool controls.
- [Anthropic web search tool](https://docs.anthropic.com/en/docs/agents-and-tools/tool-use/web-search-tool) — Messages server tool; `web_search_20250305`, `web_search_20260209`, `web_search_20260318`; dynamic filtering.
- [xAI Web Search](https://docs.x.ai/developers/tools/web-search) — server-side `web_search` tool on the Responses-compatible API; migration from Live Search.
- [Google Cloud: Grounding with Google Search](https://docs.cloud.google.com/vertex-ai/generative-ai/docs/grounding/grounding-with-google-search) — Gemini grounding using Google Search.
- [OpenRouter Web Search plugin](https://openrouter.ai/docs/guides/features/plugins/web-search) — `web` plugin / `:online`, native vs Exa engines, pricing.
- [OpenRouter Web Search server tool](https://openrouter.ai/docs/guides/features/server-tools/web-search) — unified tool schema, engines, beta.
- [OpenRouter Web Fetch server tool](https://openrouter.ai/docs/guides/features/server-tools/web-fetch) — beta; server-side URL fetch with Auto/Native/Exa engines.
- [OpenRouter: Consistent Web Search and Fetch Across Every Model](https://openrouter.ai/blog/announcements/agentic-web-tools) — vendor description of `openrouter:web_search` / `openrouter:web_fetch` and engine behavior.
- [LiteLLM Web Search](https://docs.litellm.ai/docs/completion/web_search) — gateway table mapping providers to their own search backends.

**Secondary providers**
- [SerpApi pricing](https://serpapi.com/pricing) — free 250/mo, Starter $25/1k, throughput, ZeroTrace, legal shield.
- [Linkup pricing](https://www.linkup.so/pricing) — 4,000 free queries, search/fetch/research rates, ZDR Enterprise.
- [Parallel pricing](https://docs.parallel.ai/getting-started/pricing) — Search/Extract $1–$5/1k, free monthly credits, Task pricing.
- [Parallel Search API reference](https://docs.parallel.ai/api-reference/search/search) — endpoint, `x-api-key`, request/response fields.
- [Mojeek Search API](https://www.mojeek.com/services/search/web-search-api/) — £2/£3 per 1k plans, QPS/day limits, 90-day retention, ZDR on request.
- [Valyu pricing](https://docs.valyu.ai/pricing) — timed out during this pass; not evaluated.

**Harutal internal references**
- [open-questions.md](../open-questions.md) #6, #7, #9.
- [tools.md](../design/tools.md) — web tool surface and permission defaults.
- [security.md](../design/security.md) — network policy, SSRF, credentials and redaction.
- [gui.md](../design/gui.md) — Settings screen #11 "Web search".
- [sessions.md](../design/sessions.md) — append-only log semantics.
- [ADR 0004](../adr/0004-openai-wire-protocol.md) — function tools only / no hosted model tools.
- [agent-handbook.md](../agent-handbook.md) — secrets and credential references.

[brave-web]: https://api-dashboard.search.brave.com/documentation/services/web-search
[brave-pricing]: https://api-dashboard.search.brave.com/documentation/pricing
[brave-tos]: https://api-dashboard.search.brave.com/documentation/resources/terms-of-service
[brave-help]: https://api-dashboard.search.brave.com/documentation/resources/help-feedback
[tavily-extract]: https://docs.tavily.com/documentation/api-reference/endpoint/extract
[tavily-terms]: https://www.tavily.com/terms
[tavily-ai]: https://help.tavily.com/articles/9218880805-ai-processing-training-data
[exa-pricing]: https://exa.ai/docs/admin/pricing
[exa-zdr]: https://exa.ai/docs/admin/security/zero-data-retention
[exa-privacy]: https://exa.ai/privacy-policy
[google-cse]: https://developers.google.com/custom-search/v1/overview
[google-blog]: https://programmablesearchengine.googleblog.com/2026/01/updates-to-our-web-search-products.html
[google-agent-pricing]: https://cloud.google.com/generative-ai-app-builder/pricing
[bing-retirement]: https://learn.microsoft.com/en-us/lifecycle/announcements/bing-search-api-retirement
[bing-apis]: https://www.microsoft.com/en-us/bing/apis
[azure-web-ks]: https://learn.microsoft.com/en-us/azure/search/agentic-knowledge-source-how-to-web
[webiq-pricing]: https://learn.microsoft.com/en-us/web-iq/resources/pricing
[webiq-faq]: https://learn.microsoft.com/en-us/web-iq/resources/faq
[webiq-quickstart]: https://learn.microsoft.com/en-us/web-iq/get-started/quickstart
[webiq-tou]: https://www.microsoft.com/en-us/webiq/webiq-legal
[ddg-api]: https://github.com/duckduckgo/duckduckgo-publisher/blob/master/share/site/duckduckgo/api.tx
[ddg-tos]: https://duckduckgo.com/terms
[searxng-api]: https://docs.searxng.org/dev/search_api
[searxng-license]: https://github.com/searxng/searxng/blob/master/LICENSE
[kagi-docs]: https://kagi.com/api/docs/openapi/search/search
[kagi-pricing]: https://kagi.com/api/pricing
[kagi-tos]: https://kagi.com/privacy/api
[ppx-pricing]: https://docs.perplexity.ai/docs/getting-started/pricing
[ppx-tos]: https://www.perplexity.ai/hub/legal/perplexity-api-terms-of-service
[deepseek-guide]: https://api-docs.deepseek.com/guides/search/
[deepseek-pricing]: https://api-docs.deepseek.com/quick_start/pricing
[deepseek-tos]: https://cdn.deepseek.com/policies/en-US/deepseek-open-platform-terms-of-service.html
[firecrawl-search]: https://docs.firecrawl.dev/features/search
[jina-docs]: https://docs.jina.ai/
