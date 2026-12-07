#!/usr/bin/env node
import { access, cp, mkdir, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { basename, extname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { marked } from "marked";
import {
  DEFAULT_LOCALE,
  DEFAULT_ORIGIN,
  DOC_ORDER,
  LOCALES,
  LOCALE_NAMES,
  NAV_GROUPS,
  NAV_GROUP_LABELS,
  READING_ORDER,
  REDIRECTS,
  SITE_ORIGIN_ENV,
  UI,
} from "./site-i18n.mjs";

const rootPath = fileURLToPath(new URL("../", import.meta.url));
const siteDir = join(rootPath, "site");
const i18nDocsDir = join(rootPath, "docs", "i18n");
const outDir = join(rootPath, "site-dist");

const origin = (process.env[SITE_ORIGIN_ENV] || DEFAULT_ORIGIN).replace(/\/+$/, "");
const pkg = JSON.parse(await readFile(join(rootPath, "package.json"), "utf8"));
const cargoManifest = await readFile(join(rootPath, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
const runtimeVersion = parseCargoPackageVersion(cargoManifest);

function parseCargoPackageVersion(source) {
  const packageSection = source.match(/(?:^|\n)\[package\]\s*\n([\s\S]*?)(?=\n\[|$)/)?.[1];
  const version = packageSection?.match(/^\s*version\s*=\s*"([^"]+)"\s*$/m)?.[1];
  if (!version) throw new Error("crates/herdr-mcp/Cargo.toml is missing [package].version");
  return version;
}

const uiKeys = Object.keys(UI[LOCALES[0]]).slice().sort();
for (const locale of LOCALES) {
  const keys = Object.keys(UI[locale]).slice().sort();
  for (const key of uiKeys) if (!keys.includes(key)) throw new Error(`site-i18n UI missing key "${key}" for locale "${locale}"`);
  for (const key of keys) if (!uiKeys.includes(key)) throw new Error(`site-i18n UI has unknown key "${key}" for locale "${locale}"`);
}
if (NAV_GROUP_LABELS[DEFAULT_LOCALE].length !== NAV_GROUPS.length) {
  throw new Error(`NAV_GROUP_LABELS must have one label per NAV_GROUPS entry (locale=${DEFAULT_LOCALE})`);
}
const navLabelCounts = new Map(LOCALES.map((locale) => [locale, NAV_GROUP_LABELS[locale].length]));
for (const [locale, count] of navLabelCounts) {
  if (count !== NAV_GROUPS.length) throw new Error(`NAV_GROUP_LABELS must have one label per NAV_GROUPS entry (locale=${locale})`);
}

function esc(value) {
  return String(value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function jsonForScript(value) {
  return JSON.stringify(value).replaceAll("<", "\\u003c").replaceAll(">", "\\u003e").replaceAll("&", "\\u0026");
}

function titleFromMarkdown(markdown, fallback) {
  const match = markdown.match(/^#\s+(.+)$/m);
  return match ? match[1].replace(/[`*_]/g, "").trim() : fallback;
}

function firstParagraph(markdown) {
  const lines = markdown
    .split(/\r?\n/)
    .filter((line) => !/^\s*(#|>|```|[-*+]\s|\d+\.\s|\|)/.test(line))
    .map((line) => line.trim());
  const chunks = [];
  for (const line of lines) {
    if (!line) {
      if (chunks.length) break;
      continue;
    }
    chunks.push(line);
    if (chunks.join(" ").length > 220) break;
  }
  const value = chunks.join(" ").replace(/[`*_\[\]]/g, "").replace(/\([^)]*\)/g, "");
  return value.length > 220 ? `${value.slice(0, 217)}...` : value;
}

function rewriteDocLinks(html) {
  return html.replace(/href="(\.\/)?([^"#?]+)\.md(#[^"]*)?"/g, (_m, _dot, p1, hash = "") => {
    let clean = p1;
    while (clean.startsWith("../")) clean = clean.slice(3);
    if (p1.startsWith("../")) {
      return `href="https://github.com/whshang/herdr-mcp/blob/main/${clean}${clean.endsWith(".md") ? "" : ".md"}${hash}"`;
    }
    return `href="./${clean}.html${hash}"`;
  });
}

function headingSlug(text) {
  return String(text)
    .toLowerCase()
    .replace(/<[^>]*>/g, "")
    .replace(/[`*_~]/g, "")
    .replace(/[^\p{L}\p{N}\s-]/gu, "")
    .trim()
    .replace(/\s+/g, "-")
    .replace(/-+/g, "-") || "section";
}

function plainHeading(text) {
  return String(text)
    .replace(/`([^`]+)`/g, "$1")
    .replace(/<[^>]*>/g, "")
    .replace(/(^|\s)[*_~]+|[*_~]+(?=\s|$)/g, "$1")
    .trim();
}

function renderMarkdown(source) {
  const toc = [];
  const seen = new Map();
  const renderer = new marked.Renderer();
  renderer.heading = function heading(token) {
    const inline = this.parser.parseInline(token.tokens);
    if (token.depth !== 2 && token.depth !== 3) {
      return `<h${token.depth}>${inline}</h${token.depth}>\n`;
    }
    const base = headingSlug(token.text);
    const count = seen.get(base) ?? 0;
    seen.set(base, count + 1);
    const id = count === 0 ? base : `${base}-${count + 1}`;
    toc.push({ depth: token.depth, id, title: plainHeading(token.text) });
    return `<h${token.depth} id="${esc(id)}">${inline}<a class="heading-anchor" href="#${esc(id)}" aria-label="Link to ${esc(plainHeading(token.text))}">#</a></h${token.depth}>\n`;
  };
  const html = marked.parse(source, { gfm: true, renderer });
  const wrappedTables = html.replace(/<table>([\s\S]*?)<\/table>/g, '<div class="table-wrap"><table>$1</table></div>');
  return { html: rewriteDocLinks(wrappedTables), toc };
}

function headMeta({ pre, locale, canonicalHref, alternates, xDefault, description, title }) {
  const alternatesHtml = alternates
    .map(({ lang, href }) => `<link rel="alternate" hreflang="${lang}" href="${esc(href)}">`)
    .join("\n  ");
  return `  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <meta name="description" content="${esc(description)}">
  <meta name="color-scheme" content="light dark">
  <title>${esc(title)}</title>
  <link rel="canonical" href="${esc(canonicalHref)}">
  ${alternatesHtml}
  <link rel="alternate" hreflang="x-default" href="${esc(xDefault)}">
  <link rel="icon" type="image/png" href="${pre}favicon.png">
  <link rel="stylesheet" href="${pre}style.css">`;
}

function langSwitcher({ locale, localePrefix, slug = null, current = null }) {
  const ui = UI[locale];
  const items = LOCALES.map((other) => {
    const href = slug ? `${localePrefix}${other}/${slug}.html` : `${localePrefix}${other}/index.html`;
    const active = current ? current === other : locale === other;
    return `<a href="${esc(href)}" hreflang="${esc(other)}" data-locale="${esc(other)}"${active ? ' aria-current="true"' : ""}>${esc(LOCALE_NAMES[other])}</a>`;
  });
  return `<nav class="lang-switcher" data-lang-switch aria-label="${esc(ui.langSwitcherAria)}">${items.join("")}</nav>`;
}

function versionBadgeMarkup(ui, version) {
  if (!version) return "";
  return `<a class="version-badge" href="https://github.com/whshang/herdr-mcp/releases" aria-label="${esc(ui.versionBadgeAria)}: v${esc(version)}">${esc(ui.versionBadgeAria)} v${esc(version)}</a>`;
}

function searchTriggerMarkup(ui) {
  return `<button class="search-trigger" type="button" data-search-open aria-haspopup="dialog" aria-label="${esc(ui.searchTriggerAria)}"><span aria-hidden="true">⌕</span><span class="search-label">${esc(ui.searchLabel)}</span><kbd>⌘K</kbd></button>`;
}

function topbar({ pre, locale, drawer = false, slug = null, localePrefix, version = null }) {
  const ui = UI[locale];
  const badge = versionBadgeMarkup(ui, version);
  return `<header class="topbar${drawer ? " has-drawer" : ""}">
    ${drawer ? `<button class="nav-toggle" type="button" data-nav-toggle aria-label="${esc(ui.openNav)}" aria-controls="docs-sidebar" aria-expanded="false"><span aria-hidden="true">☰</span></button>` : ""}
    <div class="brand-cell"><a class="brand" href="${pre}" aria-label="${esc(ui.brandHomeAria)}">herdr-mcp</a>${badge}</div>
    <nav class="topnav" aria-label="Primary"><a href="./" aria-current="location">${esc(ui.docsNav)}</a><a href="https://chromewebstore.google.com/detail/kpcengcaammanfnbclapecdgahdmhanp">Chrome Store</a><a href="https://github.com/whshang/herdr-mcp">GitHub</a></nav>
    <div class="topbar-actions">
      ${langSwitcher({ locale, localePrefix, slug, current: locale })}
      ${searchTriggerMarkup(ui)}
      <button class="theme-toggle" type="button" data-theme-toggle aria-label="${esc(ui.themeToggleAria)}"><span data-theme-icon aria-hidden="true">☾</span></button>
    </div>
  </header>`;
}

function sidebarNav(docsBySlug, activeSlug = "", ui, locale) {
  const groups = NAV_GROUPS.map((group, index) => `<section class="nav-group${group.secondary ? " nav-secondary" : ""}"><h2>${esc(NAV_GROUP_LABELS[locale][index])}</h2><ul>${group.slugs.map((slug) => {
    const doc = docsBySlug.get(slug);
    const active = slug === activeSlug;
    return `<li><a data-doc-slug="${esc(slug)}" href="./${esc(slug)}.html"${active ? ' aria-current="page" class="active"' : ""}>${esc(doc.title)}</a></li>`;
  }).join("")}</ul></section>`).join("");
  return `<nav class="sidebar-nav" aria-label="${esc(ui.docsSidebarAria)}">
    ${groups}
    <section class="nav-group nav-secondary"><h2>${esc(ui.historyNav)}</h2><ul><li><a href="https://github.com/whshang/herdr-mcp/tree/main/docs/history">${esc(ui.homeHistory)}</a></li></ul></section>
  </nav>`;
}

function tocMarkup(toc, ui) {
  if (!toc.length) return `<p class="toc-empty">${esc(ui.tocEmpty)}</p>`;
  return `<ol>${toc.map((item) => `<li class="toc-depth-${item.depth}"><a href="#${esc(item.id)}">${esc(item.title)}</a></li>`).join("")}</ol>`;
}

function searchUi({ pre, locale, searchIndex }) {
  const ui = UI[locale];
  const i18n = {
    hint: ui.searchHint,
    noResults: ui.searchNoResults,
    openNav: ui.openNav,
    closeNav: ui.closeNav,
    themeToLight: ui.themeToLight,
    themeToDark: ui.themeToDark,
    copy: ui.copyCode,
    copied: ui.copiedCode,
  };
  return `<dialog class="search-dialog" data-search-dialog aria-labelledby="search-title">
    <div class="search-panel">
      <div class="search-heading"><div><span class="eyebrow">${esc(ui.searchEyebrow)}</span><h2 id="search-title">${esc(ui.searchTitle)}</h2></div><button type="button" class="icon-button" data-search-close aria-label="${esc(ui.searchCloseAria)}">×</button></div>
      <label class="search-input-wrap"><span class="sr-only">${esc(ui.searchLabel)}</span><input type="search" data-search-input autocomplete="off" placeholder="${esc(ui.searchPlaceholder)}"></label>
      <div class="search-results" data-search-results aria-live="polite"><p class="search-hint">${esc(ui.searchHint)}</p></div>
    </div>
  </dialog>
  <script id="search-index" type="application/json">${jsonForScript(searchIndex)}</script>
  <script id="search-i18n" type="application/json">${jsonForScript(i18n)}</script>
  <script src="${pre}app.js" defer></script>`;
}

function retiredRedirectShell({ locale, slug, target, targetTitle, ui, runtimeVersion }) {
  const targetHref = `${origin}/docs/${locale}/${target}.html`;
  const alternates = LOCALES.map((lang) => ({ lang, href: `${origin}/docs/${lang}/${target}.html` }));
  return `<!doctype html>
<html lang="${ui.htmlLang}">
<head>
  ${headMeta({ pre: "../../", locale, canonicalHref: targetHref, alternates, xDefault: targetHref, description: "", title: `${targetTitle} · herdr-mcp` })}
  <meta http-equiv="refresh" content="0; url=./${target}.html">
</head>
<body class="docs-page">
  ${topbar({ pre: "../../", locale, drawer: true, localePrefix: "../", version: runtimeVersion })}
  <main class="redirect-note"><a href="./${target}.html">${esc(ui.redirectFollow)}</a></main>
</body>
</html>`;
}

function pageNav(docsBySlug, slug, ui) {
  const index = READING_ORDER.indexOf(slug);
  if (index < 0) return "";
  const prev = index > 0 ? docsBySlug.get(READING_ORDER[index - 1]) : null;
  const next = index < READING_ORDER.length - 1 ? docsBySlug.get(READING_ORDER[index + 1]) : null;
  return `<nav class="page-nav" aria-label="${esc(ui.pageNavAria)}">
    ${prev ? `<a class="page-nav-link prev" data-prev href="./${esc(prev.slug)}.html"><span>${esc(ui.previous)}</span><strong>← ${esc(prev.title)}</strong></a>` : `<span></span>`}
    ${next ? `<a class="page-nav-link next" data-next href="./${esc(next.slug)}.html"><span>${esc(ui.next)}</span><strong>${esc(next.title)} →</strong></a>` : `<span></span>`}
  </nav>`;
}

function groupLabelForSlug(locale, slug) {
  const idx = NAV_GROUPS.findIndex((g) => g.slugs.includes(slug));
  return idx >= 0 ? NAV_GROUP_LABELS[locale][idx] : UI[locale].docsNav;
}

function articleShell({ locale, doc, body, toc, docsBySlug, searchIndex, version }) {
  const pre = "../../";
  const ui = UI[locale];
  const selfHref = `${origin}/docs/${locale}/${doc.slug}.html`;
  const alternates = LOCALES.map((lang) => ({ lang, href: `${origin}/docs/${lang}/${doc.slug}.html` }));
  const xDefault = `${origin}/docs/${DEFAULT_LOCALE}/${doc.slug}.html`;
  const copyButton = `<button type="button" class="code-copy" data-copy-code aria-label="${esc(ui.copyCode)}">${esc(ui.copyCode)}</button>`;
  const bodyWithCopy = body.replace(/<pre(>|[ >])/g, (_m, rest) => `<pre${rest}${copyButton}`);
  const groupLabel = groupLabelForSlug(locale, doc.slug);
  return `<!doctype html>
<html lang="${ui.htmlLang}">
<head>
  ${headMeta({ pre, locale, canonicalHref: selfHref, alternates, xDefault, description: doc.description, title: `${doc.title} · herdr-mcp` })}
</head>
<body class="docs-page">
  ${topbar({ pre, locale, drawer: true, slug: doc.slug, localePrefix: "../", version })}
  <div class="nav-overlay" data-nav-overlay hidden></div>
  <div class="docs-layout">
    <aside class="sidebar" id="docs-sidebar" data-sidebar>${sidebarNav(docsBySlug, doc.slug, ui, locale)}</aside>
    <main class="article-column">
      <div class="doc-eyebrow"><span class="eyebrow">${esc(groupLabel)}</span></div>
      <article class="doc-body" data-doc-slug="${esc(doc.slug)}">${bodyWithCopy}</article>
      ${doc.slug === READING_ORDER[0] ? agentIntroBlock(ui, pre) : ""}
      ${pageNav(docsBySlug, doc.slug, ui)}
      <footer class="docs-footer"><a href="https://github.com/whshang/herdr-mcp/blob/main/docs/i18n/${esc(locale)}/${esc(doc.slug)}.md">${esc(ui.editSource)}</a></footer>
    </main>
    <aside class="toc" aria-label="${esc(ui.onThisPage)}"><div class="toc-inner"><h2>${esc(ui.onThisPage)}</h2>${tocMarkup(toc, ui)}</div></aside>
  </div>
  ${searchUi({ pre, locale, searchIndex })}
</body>
</html>`;
}

function agentIntroBlock(ui, pre) {
  return `<section class="agent-intro" data-agent-intro>
    <div class="agent-intro-head"><span class="eyebrow">Quick Agent Bootstrap</span><h2>${esc(ui.agentIntroTitle)}</h2><p>${esc(ui.agentIntroLead)}</p></div>
    <pre class="agent-prompt" tabindex="0"><button type="button" class="code-copy" data-copy-code aria-label="${esc(ui.copyCode)}">${esc(ui.copyCode)}</button><code>${esc(ui.agentPrompt)}</code></pre>
    <p class="agent-intro-note"><a href="${pre}herdr-mcp-SKILL.md">${esc(ui.agentSkillLink)}</a></p>
  </section>`;
}

function archSvgFilename(locale) {
  if (locale === "zh-CN") return "architecture-zh.svg";
  if (locale === "ja") return "architecture-ja.svg";
  return "architecture-en.svg";
}

function scopeInlineArchSvg(svgRaw, idSuffix) {
  let scoped = svgRaw
    .replace(/^<svg\b/, '<svg class="arch-svg"')
    .replaceAll("arch-title", `arch-title-${idSuffix}`)
    .replaceAll("arch-desc", `arch-desc-${idSuffix}`)
    .replaceAll("arrow-accent", `arrow-accent-${idSuffix}`)
    .replaceAll("arrow-emerald", `arrow-emerald-${idSuffix}`)
    .replace(/@media\s*\(prefers-color-scheme:\s*dark\)\s*\{\s*:root\s*\{([\s\S]*?)\}\s*\}/, ":root[data-theme=\"dark\"] .arch-svg {$1}")
    .replace(/:root\s*\{/, ".arch-svg {")
    .replace(/--([a-z-]+):/g, "--arch-$1:")
    .replace(/var\(--([a-z-]+)\)/g, "var(--arch-$1)");
  return scoped;
}

function catalogDirectoryMarkup(docsBySlug, locale) {
  const primaryGroups = NAV_GROUPS.map((group, index) => ({ group, label: NAV_GROUP_LABELS[locale][index] }))
    .filter(({ group }) => !group.secondary && group.slugs.length > 0);
  return `<div class="catalog-groups">${primaryGroups.map(({ group, label }) => {
    const items = group.slugs.map((slug) => {
      const doc = docsBySlug.get(slug);
      return `<li><a href="./${esc(slug)}.html">→ ${esc(doc.title)}</a></li>`;
    }).join("");
    return `<article class="catalog-group-card"><h3>${esc(label)}</h3><ul>${items}</ul></article>`;
  }).join("")}</div>`;
}

function localeEntryShell({ locale, docsBySlug, searchIndex, version }) {
  const pre = "../../";
  const ui = UI[locale];
  const selfHref = `${origin}/docs/${locale}/`;
  const alternates = LOCALES.map((lang) => ({ lang, href: `${origin}/docs/${lang}/` }));
  const xDefault = `${origin}/docs/${DEFAULT_LOCALE}/`;
  const archSvgMarkup = archSvgByLocale.get(locale) || `<img src="${pre}assets/${archSvgFilename(locale)}" alt="${esc(ui.homeFlowTitle)}">`;
  return `<!doctype html>
<html lang="${ui.htmlLang}">
<head>
  ${headMeta({ pre, locale, canonicalHref: selfHref, alternates, xDefault, description: ui.indexLead, title: `herdr-mcp · ${ui.docsNav}` })}
</head>
<body class="docs-page docs-home-page">
  ${topbar({ pre, locale, drawer: true, localePrefix: "../", version })}
  <div class="nav-overlay" data-nav-overlay hidden></div>
  <div class="docs-layout">
    <aside class="sidebar" id="docs-sidebar" data-sidebar>${sidebarNav(docsBySlug, "", ui, locale)}</aside>
    <main class="article-column docs-home-column">
      <section class="docs-hero home-hero" id="start">
        <div class="home-hero-copy">
          <span class="eyebrow">${esc(ui.indexEyebrow)}</span>
          <h1>${esc(ui.indexTitle)}</h1>
          <p>${esc(ui.indexLead)}</p>
          <div class="hero-actions">
            <a class="button primary" href="./agent-install.html">${esc(ui.indexCtaConnect)}</a>
            <a class="button" href="./overview.html">${esc(ui.indexCtaArchitecture)}</a>
          </div>
        </div>
        <div class="home-arch-card" aria-label="${esc(ui.homeFlowTitle)}">
          ${archSvgMarkup}
        </div>
      </section>

      <div class="docs-paths">
        <section class="agent-intro home-install" data-agent-intro id="agent-install">
          <div class="agent-intro-head"><span class="eyebrow">01 · ${esc(ui.homeAgentPathTitle)}</span><h2>${esc(ui.agentIntroTitle)}</h2><p>${esc(ui.agentIntroLead)}</p></div>
          <pre class="agent-prompt" tabindex="0"><button type="button" class="code-copy" data-copy-code aria-label="${esc(ui.copyCode)}">${esc(ui.copyCode)}</button><code>${esc(ui.agentPrompt)}</code></pre>
          <p class="agent-intro-note"><a href="./agent-install.html">${esc(ui.agentSkillLink)} →</a></p>
        </section>

        <section class="home-section" id="catalog">
          <div class="index-group-heading"><span class="eyebrow">02 · ${esc(ui.catalogEyebrow)}</span><h2>${esc(ui.catalogTitle)}</h2><p>${esc(ui.catalogLead)}</p></div>
          ${catalogDirectoryMarkup(docsBySlug, locale)}
        </section>

        <section class="home-section" id="paths">
          <div class="index-group-heading"><span class="eyebrow">03</span><h2>${esc(ui.homePathsTitle)}</h2></div>
          <div class="docs-grid">
            <article class="doc-card"><h2><a href="./agent-install.html">${esc(ui.homeAgentPathTitle)}</a></h2><p>${esc(ui.homeAgentPathBody)}</p></article>
            <article class="doc-card"><h2><a href="./install.html">${esc(ui.homeManualPathTitle)}</a></h2><p>${esc(ui.homeManualPathBody)}</p></article>
            <article class="doc-card"><h2><a href="./terminal-channels.html">${esc(ui.homeChannelsTitle)}</a></h2><p>${esc(ui.homeChannelsBody)}</p></article>
            <article class="doc-card"><h2><a href="./extension.html">${esc(ui.homeBrowserPathTitle)}</a></h2><p>${esc(ui.homeBrowserPathBody)}</p></article>
          </div>
        </section>

        <section class="home-section" id="handoffs">
          <div class="index-group-heading"><span class="eyebrow">04</span><h2>${esc(ui.homeHandoffsTitle)}</h2></div>
          <div class="docs-grid">
            <article class="doc-card handoff-card"><h2>${esc(ui.homeCloudflareTitle)}</h2><p>${esc(ui.homeCloudflareBody)}</p></article>
            <article class="doc-card handoff-card"><h2>${esc(ui.homeChatgptTitle)}</h2><p>${esc(ui.homeChatgptBody)}</p></article>
          </div>
        </section>

        <section class="home-section home-research" id="research">
          <div><span class="eyebrow">05 · Architecture</span><h2>${esc(ui.homeResearchTitle)}</h2><p>${esc(ui.homeResearchBody)}</p></div>
          <a class="button" href="./herdr-vs-ecosystem.html">${esc(ui.homeResearchLink)} →</a>
        </section>

        <section class="home-section" id="support">
          <div class="index-group-heading"><span class="eyebrow">06</span><h2>${esc(ui.homeSupportTitle)}</h2></div>
          <div class="docs-grid home-three">
            <article class="doc-card"><h2><a href="./troubleshooting.html">${esc(docsBySlug.get("troubleshooting").title)}</a></h2><p>${esc(docsBySlug.get("troubleshooting").description)}</p></article>
            <article class="doc-card"><h2><a href="./architecture.html">${esc(docsBySlug.get("architecture").title)}</a></h2><p>${esc(docsBySlug.get("architecture").description)}</p></article>
            <article class="doc-card"><h2><a href="https://github.com/whshang/herdr-mcp/tree/main/docs/history">${esc(ui.homeHistory)}</a></h2><p>${esc(ui.historyNav)}</p></article>
          </div>
        </section>
      </div>
      <footer class="docs-footer"><a href="https://github.com/whshang/herdr-mcp">GitHub</a><a href="./privacy.html">${esc(docsBySlug.get("privacy").title)}</a></footer>
    </main>
    <aside class="toc" aria-label="${esc(ui.onThisPage)}"><div class="toc-inner"><h2>${esc(ui.onThisPage)}</h2><ol><li class="toc-depth-2"><a href="#agent-install">${esc(ui.homeAgentPathTitle)}</a></li><li class="toc-depth-2"><a href="#catalog">${esc(ui.catalogTitle)}</a></li><li class="toc-depth-2"><a href="#paths">${esc(ui.homePathsTitle)}</a></li><li class="toc-depth-2"><a href="#handoffs">${esc(ui.homeHandoffsTitle)}</a></li><li class="toc-depth-2"><a href="#research">${esc(ui.homeResearchTitle)}</a></li></ol></div></aside>
  </div>
  ${searchUi({ pre, locale, searchIndex })}
</body>
</html>`;
}

function docsRedirectShell() {
  const ui = UI[DEFAULT_LOCALE];
  const homes = Object.fromEntries(LOCALES.map((locale) => [locale, `./${locale}/`]));
  const enHome = `${origin}/docs/${DEFAULT_LOCALE}/`;
  const alternates = LOCALES.map((locale) => ({ lang: locale, href: `${origin}/docs/${locale}/` }));
  return `<!doctype html>
<html lang="${ui.htmlLang}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <meta name="description" content="${esc(ui.indexLead)}">
  <meta name="color-scheme" content="light dark">
  <title>herdr-mcp ${esc(ui.docsNav)}</title>
  <link rel="canonical" href="${esc(enHome)}">
  ${alternates.map(({ lang, href }) => `<link rel="alternate" hreflang="${lang}" href="${esc(href)}">`).join("\n  ")}
  <link rel="alternate" hreflang="x-default" href="${esc(enHome)}">
  <meta http-equiv="refresh" content="0; url=./${DEFAULT_LOCALE}/">
  <link rel="icon" type="image/png" href="../favicon.png">
  <link rel="stylesheet" href="../style.css">
</head>
<body class="docs-index-page">
  <main class="docs-index"><div class="redirect-note"><span class="eyebrow">${esc(ui.docsNav)}</span><h1>herdr-mcp ${esc(ui.docsNav)}</h1><p>${esc(ui.indexLead)}</p><p class="redirect-links">${LOCALES.map((locale) => `<a href="./${locale}/">${esc(LOCALE_NAMES[locale])}</a>`).join("")}</p></div></main>
  <script>
    var langKey = "herdr-docs-lang";
    var homes = ${JSON.stringify(homes)};
    var fallback = "${DEFAULT_LOCALE}";
    function pick() {
      var saved = null;
      try { saved = localStorage.getItem(langKey); } catch (e) { /* storage blocked */ }
      if (saved && homes[saved]) return saved;
      var langs = navigator.languages || [navigator.language];
      for (var i = 0; i < langs.length; i++) {
        var tag = (langs[i] || "").toLowerCase();
        if (tag.indexOf("zh") === 0) return "zh-CN";
        if (tag.indexOf("ja") === 0) return "ja";
      }
      return fallback;
    }
    location.replace(homes[pick()]);
  </script>
</body>
</html>`;
}

await rm(outDir, { recursive: true, force: true });
await mkdir(outDir, { recursive: true });
await cp(siteDir, outDir, { recursive: true });
await mkdir(join(outDir, "docs"), { recursive: true });
await mkdir(join(outDir, "assets"), { recursive: true });

for (const svgName of ["architecture-en.svg", "architecture-zh.svg", "architecture-ja.svg"]) {
  const srcSvg = join(rootPath, "assets", svgName);
  try {
    await access(srcSvg);
    await cp(srcSvg, join(outDir, "assets", svgName));
  } catch { /* svg optional in synthetic minimal test fixtures */ }
}

const archSvgByLocale = new Map();
for (const locale of LOCALES) {
  try {
    const raw = await readFile(join(rootPath, "assets", archSvgFilename(locale)), "utf8");
    archSvgByLocale.set(locale, scopeInlineArchSvg(raw, `hub-${locale}`));
  } catch { /* fallback to img when absent */ }
}

const byLocale = new Map();
for (const locale of LOCALES) {
  const dir = join(i18nDocsDir, locale);
  const entries = (await readdir(dir, { withFileTypes: true }))
    .filter((entry) => entry.isFile() && extname(entry.name) === ".md")
    .sort((a, b) => a.name.localeCompare(b.name));
  const slugs = entries.map((entry) => basename(entry.name, ".md"));
  const duplicates = slugs.filter((slug, index) => slugs.indexOf(slug) !== index);
  const missing = DOC_ORDER.filter((slug) => !slugs.includes(slug));
  const extra = slugs.filter((slug) => !DOC_ORDER.includes(slug));
  if (duplicates.length || missing.length || extra.length) {
    throw new Error(
      `locale ${locale} must contain exactly the ${DOC_ORDER.length} logical docs: duplicates=${duplicates.join(",") || "none"}; missing=${missing.join(",") || "none"}; extra=${extra.join(",") || "none"}`
    );
  }
  const docs = [];
  for (const entry of entries) {
    const source = await readFile(join(dir, entry.name), "utf8");
    const slug = basename(entry.name, ".md");
    docs.push({
      slug,
      locale,
      source,
      title: titleFromMarkdown(source, slug),
      description: firstParagraph(source) || "herdr-mcp documentation",
    });
  }
  const docsBySlug = new Map(docs.map((doc) => [doc.slug, doc]));
  const rendered = new Map();
  for (const doc of docs) rendered.set(doc.slug, renderMarkdown(doc.source));
  const searchIndex = DOC_ORDER.map((slug) => {
    const doc = docsBySlug.get(slug);
    const page = rendered.get(slug);
    return {
      title: doc.title,
      description: doc.description,
      href: `./${slug}.html`,
      headings: page.toc.map((item) => item.title),
    };
  });
  byLocale.set(locale, { docsBySlug, rendered, searchIndex });
}

function otherLocaleAliases({ byLocale, locale, slug }) {
  const aliases = [];
  for (const other of LOCALES) {
    if (other === locale) continue;
    const data = byLocale.get(other);
    const otherDoc = data.docsBySlug.get(slug);
    const otherPage = data.rendered.get(slug);
    if (!otherDoc || !otherPage) continue;
    aliases.push(otherDoc.title, otherDoc.description, ...otherPage.toc.map((heading) => heading.title));
  }
  return [...new Set(aliases)].filter((text) => typeof text === "string" && text.length > 0);
}

for (const locale of LOCALES) {
  const { docsBySlug, rendered, searchIndex } = byLocale.get(locale);
  for (const item of searchIndex) {
    const slug = item.href.replace(/^\.\//, "").replace(/\.html$/, "");
    item.aliases = otherLocaleAliases({ byLocale, locale, slug });
  }
  byLocale.set(locale, { docsBySlug, rendered, searchIndex });
}

for (const locale of LOCALES) {
  const { docsBySlug, rendered, searchIndex } = byLocale.get(locale);
  const localeOut = join(outDir, "docs", locale);
  await mkdir(localeOut, { recursive: true });
  for (const slug of DOC_ORDER) {
    const doc = docsBySlug.get(slug);
    const page = rendered.get(slug);
    await writeFile(
      join(localeOut, `${slug}.html`),
      articleShell({ locale, doc, body: page.html, toc: page.toc, docsBySlug, searchIndex, version: runtimeVersion })
    );
  }
  for (const [slug, target] of Object.entries(REDIRECTS)) {
    const targetTitle = docsBySlug.get(target)?.title ?? target;
    await writeFile(
      join(localeOut, `${slug}.html`),
      retiredRedirectShell({ locale, slug, target, targetTitle, ui: UI[locale], runtimeVersion })
    );
  }
  await writeFile(join(localeOut, "index.html"), localeEntryShell({ locale, docsBySlug, searchIndex, version: runtimeVersion }));
}

// Enrich landing pages with dynamic version badge, ⌘K search trigger/dialog, and copy buttons.
for (const [locale, relFile, pre, docsBase] of [
  ["en", "index.html", "./", "./docs/en/"],
  ["zh-CN", "zh-CN/index.html", "../", "../docs/zh-CN/"],
  ["ja", "ja/index.html", "../", "../docs/ja/"],
]) {
  const landingPath = join(outDir, relFile);
  try {
    let html = await readFile(landingPath, "utf8");
    const ui = UI[locale];
    const landingSearchIndex = byLocale.get(locale).searchIndex.map((item) => ({
      ...item,
      href: item.href.replace(/^\.\//, docsBase),
    }));
    html = html
      .replace("<!--HERDR_VERSION_BADGE-->", versionBadgeMarkup(ui, runtimeVersion))
      .replace("<!--HERDR_SEARCH_TRIGGER-->", searchTriggerMarkup(ui))
      .replace(
        "<!--HERDR_COPY_BUTTON-->",
        `<button type="button" class="code-copy" data-copy-code aria-label="${esc(ui.copyCode)}">${esc(ui.copyCode)}</button>`
      )
      .replace("<!--HERDR_ARCH_SVG-->", () => {
        const rawPath = join(rootPath, "assets", archSvgFilename(locale));
        return archSvgByLocale.has(locale)
          ? archSvgByLocale.get(locale).replaceAll(`hub-${locale}`, `landing-${locale}`)
          : `<img src="${pre}assets/${archSvgFilename(locale)}" alt="herdr-mcp architecture">`;
      })
      .replace("<!--HERDR_SEARCH_UI-->", searchUi({ pre, locale, searchIndex: landingSearchIndex }));
    await writeFile(landingPath, html);
  } catch { /* skip if absent */ }
}

await writeFile(join(outDir, "docs", "index.html"), docsRedirectShell());

const commit = process.env.HERDR_SITE_COMMIT || process.env.GITHUB_SHA || "working-tree";
const skillSource = join(rootPath, "assets", "herdr-mcp-SKILL.md");
let skill = null;
try {
  await access(skillSource);
  await cp(skillSource, join(outDir, "herdr-mcp-SKILL.md"));
  skill = "./herdr-mcp-SKILL.md";
} catch { /* skill ships with newer releases; Pages remains deployable without it */ }
await writeFile(join(outDir, "release.json"), `${JSON.stringify({
  name: pkg.name,
  version: runtimeVersion,
  commit,
  docs: "./docs/",
  skill,
}, null, 2)}\n`);
await writeFile(join(outDir, ".nojekyll"), "");

console.log(JSON.stringify({
  ok: true,
  output: "site-dist",
  locales: LOCALES.map((l) => `${l}*${DOC_ORDER.length}`),
  docs: DOC_ORDER.length,
  version: runtimeVersion,
  commit,
}));
