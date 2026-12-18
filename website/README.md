# STRIKER website

The public landing page, as plain static files: hand-written HTML and CSS, self-hosted fonts, no
JavaScript, no build step and no npm dependencies. What is in `public/` is exactly what is served,
so search engines and LLM crawlers read the full content without running anything.

```
public/
  index.html       the landing page
  404.html         served for unknown paths
  styles.css       all styling; colours and fonts are custom properties on :root
  hero.svg         animated hero background (honours prefers-reduced-motion)
  fonts/           Inter, Space Grotesk, JetBrains Mono (latin subsets, SIL OFL 1.1)
  llms.txt         plain-text summary for LLMs (https://llmstxt.org)
  robots.txt       allows all crawlers, points at the sitemap
  sitemap.xml
  _headers         security headers and font caching (Cloudflare)
  favicon.svg
wrangler.toml      Cloudflare Workers static-assets config
```

## Preview locally

Any static file server works, e.g. `python3 -m http.server -d website/public 8000`, or
`npx wrangler@4 dev` from `website/` to also apply `_headers` and the 404 page.

## Deploy (Cloudflare)

Every push to `main` that touches `website/` deploys it through
`.github/workflows/website.yml`; it can also be run by hand from the Actions tab. The workflow
needs two repository secrets:

- `STRIKER_CLOUDFLARE_API_TOKEN`: create one in the Cloudflare dashboard (My Profile → API Tokens →
  Create Token → "Edit Cloudflare Workers" template, limited to the account that hosts the site).
- `STRIKER_CLOUDFLARE_ACCOUNT_ID`: shown by `npx wrangler@4 whoami` or on the account's dashboard home.

To deploy by hand instead, run `npx wrangler@4 deploy` from `website/` after `npx wrangler@4 login`.

## Before launch

The production domain is not decided yet. `striker.example` and `docs.striker.example` are
placeholders; replace them everywhere with

```
grep -rl 'striker\.example' website/public | xargs sed -i 's/docs\.striker\.example/DOCS_HOST/g; s/striker\.example/SITE_HOST/g'
```

Also open:

- "Talk to us" links to `#contact`, which has no contact channel yet (add an email or form link).
- There is no social preview image (`og:image`); add a 1200×630 PNG and the `og:image` and
  `twitter:card=summary_large_image` tags when there is one.

## Editing

When you change copy in `index.html`, update `llms.txt` to match: it is the version LLM tools read.
Add new pages as `public/<name>/index.html` (served at `/<name>/`) and list them in `sitemap.xml`.

## Docs

Developer docs are planned on Mintlify, hosted by Mintlify on the docs subdomain and kept in their
own folder (e.g. `website/docs/` with a `docs.json`), separate from this landing page. Mintlify
generates its own sitemap and `llms.txt`/`llms-full.txt`; link the docs `llms.txt` from ours. If
docs should live under `/docs` on the main domain instead, Mintlify supports that through a
Cloudflare Worker proxy.

If the site grows beyond a few pages and repeating the header and footer gets painful, move to a
static site generator such as Astro (static output, no client JS by default) at that point.
