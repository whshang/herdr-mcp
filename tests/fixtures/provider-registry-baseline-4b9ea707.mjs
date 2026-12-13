// Verbatim baseline slices from git show origin/main:extension/background.js (commit 4b9ea707).
// Kept checked in so differential tests never depend on origin/main remaining pre-refactor.
import { chatGptConversationInfo } from "../../extension/continuity-core.js";
import { conversationInfoFromSupportedUrl } from "../../extension/binding-core.js";

const BASELINE_CONSTANTS = "const CORE_TAB_URLS = [\"*://claude.ai/*\", \"*://chatgpt.com/*\"];\nconst EXPERIMENTAL_TAB_URLS = {\n  \"z.ai\": \"*://chat.z.ai/*\",\n  deepseek: \"*://chat.deepseek.com/*\",\n  gemini: \"*://gemini.google.com/*\",\n};\nconst EXPERIMENTAL_SITE_PERMISSION_PATTERNS = {\n  \"z.ai\": \"https://chat.z.ai/*\",\n  deepseek: \"https://chat.deepseek.com/*\",\n  gemini: \"https://gemini.google.com/*\",\n};\nconst SUPPORTED_DYNAMIC_TAB_URLS = { grok: \"*://grok.com/*\" };\nconst SUPPORTED_SITE_PERMISSION_PATTERNS = { grok: \"https://grok.com/*\" };\nconst EXPERIMENTAL_CONTENT_SCRIPTS = [\n  {\n    id: \"herdr-experimental-zai\",\n    site: \"z.ai\",\n    matches: [\"https://chat.z.ai/*\"],\n    js: [\n      \"content/base.js\", \"content/injector/zai.js\", \"content/webmcp/speaks-json.js\",\n      \"content/webmcp/json-bridge-core.js\", \"content/webmcp/json-bridge.js\", \"performance-core.js\",\n      \"content/hud/state-view.js\", \"content/hud/tooltip.js\", \"content/hud/renderer.js\",\n      \"content/hud/hud.js\", \"content/wake.js\",\n    ],\n    runAt: \"document_idle\",\n    persistAcrossSessions: true,\n  },\n  {\n    id: \"herdr-experimental-deepseek\",\n    site: \"deepseek\",\n    matches: [\"https://chat.deepseek.com/*\"],\n    js: [\n      \"content/base.js\", \"content/injector/deepseek.js\", \"content/webmcp/speaks-json.js\",\n      \"content/webmcp/json-bridge-core.js\", \"content/webmcp/json-bridge.js\", \"performance-core.js\",\n      \"content/hud/state-view.js\", \"content/hud/tooltip.js\", \"content/hud/renderer.js\",\n      \"content/hud/hud.js\", \"content/wake.js\",\n    ],\n    runAt: \"document_idle\",\n    persistAcrossSessions: true,\n  },\n  {\n    id: \"herdr-experimental-gemini\",\n    site: \"gemini\",\n    matches: [\"https://gemini.google.com/*\"],\n    js: [\n      \"content/base.js\", \"content/injector/gemini.js\", \"performance-core.js\",\n      \"content/hud/state-view.js\", \"content/hud/tooltip.js\", \"content/hud/renderer.js\",\n      \"content/hud/hud.js\", \"content/wake.js\",\n    ],\n    runAt: \"document_idle\",\n    persistAcrossSessions: true,\n  },\n];\nconst SUPPORTED_DYNAMIC_CONTENT_SCRIPTS = [\n  {\n    id: \"herdr-supported-grok\",\n    site: \"grok\",\n    matches: [\"https://grok.com/*\"],\n    js: [\n      \"content/base.js\", \"content/injector/grok.js\", \"performance-core.js\",\n      \"content/hud/state-view.js\", \"content/hud/tooltip.js\", \"content/hud/renderer.js\",\n      \"content/hud/hud.js\", \"content/wake.js\",\n    ],\n    runAt: \"document_idle\",\n    persistAcrossSessions: true,\n  },\n];\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS = [\"herdr-experimental-grok\"];";
const BASELINE_TAB_URLS = "function experimentalSiteEnabled(site) {\n  if (site === \"z.ai\") return CFG.experimentalZAiEnabled === true;\n  if (site === \"deepseek\") return CFG.experimentalDeepSeekEnabled === true;\n  if (site === \"gemini\") return CFG.experimentalGeminiEnabled === true;\n  return true;\n}\n\nasync function activeH2WTabUrls() {\n  const urls = [...CORE_TAB_URLS];\n  for (const [site, pattern] of Object.entries(EXPERIMENTAL_TAB_URLS)) {\n    if (experimentalSiteEnabled(site)) urls.push(pattern);\n  }\n  for (const [site, pattern] of Object.entries(SUPPORTED_DYNAMIC_TAB_URLS)) {\n    const permissionPattern = SUPPORTED_SITE_PERMISSION_PATTERNS[site];\n    if (permissionPattern && await hasHostPermission(permissionPattern)) urls.push(pattern);\n  }\n  return urls;\n}\n\nasync function activeH2WTabUrlsForProvider(provider) {\n  const urls = await activeH2WTabUrls();\n  const pattern = provider === \"chatgpt\"\n    ? \"*://chatgpt.com/*\"\n    : provider === \"claude\"\n      ? \"*://claude.ai/*\"\n      : EXPERIMENTAL_TAB_URLS[provider] || SUPPORTED_DYNAMIC_TAB_URLS[provider] || null;\n  if (!pattern) return urls;\n  return urls.includes(pattern) ? [pattern] : [];\n}\n";
const BASELINE_SYNC = "async function syncExperimentalContentScripts() {\n  if (!chrome.scripting?.getRegisteredContentScripts\n    || !chrome.scripting?.registerContentScripts\n    || !chrome.scripting?.unregisterContentScripts) return;\n  const ids = EXPERIMENTAL_CONTENT_SCRIPTS.map((spec) => spec.id);\n  let current = [];\n  try { current = await chrome.scripting.getRegisteredContentScripts({ ids }); } catch (_) { return; }\n  const registered = new Set(current.map((item) => item.id));\n  for (const spec of EXPERIMENTAL_CONTENT_SCRIPTS) {\n    const { site, ...registration } = spec;\n    const permitted = experimentalSiteEnabled(site)\n      && await hasHostPermission(EXPERIMENTAL_SITE_PERMISSION_PATTERNS[site]);\n    if (!permitted) {\n      if (registered.has(spec.id)) {\n        try { await chrome.scripting.unregisterContentScripts({ ids: [spec.id] }); } catch (_) {}\n      }\n      continue;\n    }\n    let newlyRegistered = false;\n    try {\n      if (registered.has(spec.id) && chrome.scripting?.updateContentScripts) {\n        await chrome.scripting.updateContentScripts([registration]);\n      } else if (!registered.has(spec.id)) {\n        await chrome.scripting.registerContentScripts([registration]);\n        newlyRegistered = true;\n      }\n    } catch (error) {\n      callLog(`experimental content script sync failed for ${site}:`, error?.message || String(error));\n      continue;\n    }\n    if (newlyRegistered) await reloadOpenTabsAfterDynamicRegistration(site, registration.matches);\n  }\n}\n\nasync function syncSupportedContentScripts() {\n  if (!chrome.scripting?.getRegisteredContentScripts\n    || !chrome.scripting?.registerContentScripts\n    || !chrome.scripting?.unregisterContentScripts) return;\n  const ids = [\n    ...SUPPORTED_DYNAMIC_CONTENT_SCRIPTS.map((spec) => spec.id),\n    ...RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS,\n  ];\n  let current = [];\n  try { current = await chrome.scripting.getRegisteredContentScripts({ ids }); } catch (_) { return; }\n  const registered = new Set(current.map((item) => item.id));\n  for (const retiredId of RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS) {\n    if (!registered.has(retiredId)) continue;\n    try { await chrome.scripting.unregisterContentScripts({ ids: [retiredId] }); } catch (_) {}\n  }\n  for (const spec of SUPPORTED_DYNAMIC_CONTENT_SCRIPTS) {\n    const { site, ...registration } = spec;\n    const permitted = await hasHostPermission(SUPPORTED_SITE_PERMISSION_PATTERNS[site]);\n    if (!permitted) {\n      if (registered.has(spec.id)) {\n        try { await chrome.scripting.unregisterContentScripts({ ids: [spec.id] }); } catch (_) {}\n      }\n      continue;\n    }\n    let newlyRegistered = false;\n    try {\n      if (registered.has(spec.id) && chrome.scripting?.updateContentScripts) {\n        await chrome.scripting.updateContentScripts([registration]);\n      } else if (!registered.has(spec.id)) {\n        await chrome.scripting.registerContentScripts([registration]);\n        newlyRegistered = true;\n      }\n    } catch (error) {\n      callLog(`supported content script sync failed for ${site}:`, error?.message || String(error));\n      continue;\n    }\n    if (newlyRegistered) await reloadOpenTabsAfterDynamicRegistration(site, registration.matches);\n  }\n}\n\nasync function syncDynamicContentScripts() {\n  await syncExperimentalContentScripts();\n  await syncSupportedContentScripts();\n}\n";
const BASELINE_URL_PARSERS = "function browserConversationInfoFromSupportedUrl(rawUrl) {\n  const core = conversationInfoFromSupportedUrl(rawUrl);\n  if (core) return core;\n  const claude = claudeConversationInfo(rawUrl);\n  if (claude) return claude;\n  const grok = grokConversationInfo(rawUrl);\n  if (grok) return grok;\n  if (experimentalSiteEnabled(\"gemini\")) {\n    const gemini = geminiConversationInfo(rawUrl);\n    if (gemini) return gemini;\n  }\n  return null;\n}\n\nfunction providerProjectPageKey(site, projectId) {\n  const rawId = String(projectId || \"\").trim();\n  if (!rawId) return null;\n  if (site === \"chatgpt\" && /^g-p-[A-Za-z0-9_-]+$/.test(rawId)) {\n    return `https://chatgpt.com/g/${encodeURIComponent(rawId)}`;\n  }\n  if (![\"claude\", \"grok\"].includes(site)\n      || !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(rawId)) {\n    return null;\n  }\n  const id = rawId.toLowerCase();\n  const origin = site === \"claude\" ? \"https://claude.ai\" : \"https://grok.com\";\n  return `${origin}/project/${id}`;\n}\n\nfunction browserProjectPageInfoFromSupportedUrl(rawUrl) {\n  try {\n    const url = new URL(String(rawUrl || \"\"));\n    const site = url.origin === \"https://claude.ai\"\n      ? \"claude\"\n      : url.origin === \"https://grok.com\"\n        ? \"grok\"\n        : null;\n    if (!site) return null;\n    const projectMatch = url.pathname.match(\n      /^\\/project\\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\\/?$/i,\n    );\n    if (!projectMatch) return null;\n    if (site === \"grok\" && url.searchParams.has(\"chat\")) return null;\n    const projectId = projectMatch[1].toLowerCase();\n    return {\n      site,\n      project_id: projectId,\n      conversation_id: null,\n      convKey: null,\n      pageKey: `${url.origin}/project/${projectId}`,\n    };\n  } catch (_) {\n    return null;\n  }\n}\n\nfunction browserSiteHomeInfoFromSupportedUrl(rawUrl) {\n  try {\n    const url = new URL(String(rawUrl || \"\"));\n    const site = url.origin === \"https://claude.ai\"\n      ? \"claude\"\n      : url.origin === \"https://grok.com\"\n        ? \"grok\"\n        : null;\n    if (!site || url.pathname !== \"/\" || url.search || url.hash) return null;\n    return {\n      site,\n      project_id: null,\n      conversation_id: null,\n      convKey: null,\n      pageKey: null,\n      is_site_home: true,\n    };\n  } catch (_) {\n    return null;\n  }\n}\n\nfunction browserPageContextInfoFromSupportedUrl(rawUrl) {\n  return browserConversationInfoFromSupportedUrl(rawUrl)\n    || browserProjectPageInfoFromSupportedUrl(rawUrl)\n    || browserSiteHomeInfoFromSupportedUrl(rawUrl);\n}\n";
const BASELINE_CONV_PARSERS = "function geminiConversationInfo(rawUrl) {\n  try {\n    const url = new URL(String(rawUrl || \"\"));\n    if (url.origin !== \"https://gemini.google.com\") return null;\n    const appMatch = url.pathname.match(/^\\/app\\/([^/?#]+)\\/?$/);\n    const sparkMatch = url.pathname.match(/^\\/u\\/([0-9]{1,3})\\/spark\\/chat\\/([^/?#]+)\\/?$/);\n    const encodedId = appMatch?.[1] || sparkMatch?.[2] || null;\n    if (!encodedId) return null;\n    const conversationId = decodeURIComponent(encodedId);\n    if (!conversationId || conversationId.length > 512 || /[\\u0000-\\u001f\\u007f]/.test(conversationId)) return null;\n    const convKey = appMatch\n      ? `${url.origin}/app/${encodeURIComponent(conversationId)}`\n      : `${url.origin}/u/${sparkMatch[1]}/spark/chat/${encodeURIComponent(conversationId)}`;\n    return {\n      site: \"gemini\",\n      conversation_id: conversationId,\n      project_id: null,\n      convKey,\n    };\n  } catch (_) {\n    return null;\n  }\n}\n\nfunction claudeConversationInfo(rawUrl) {\n  try {\n    const url = new URL(String(rawUrl || \"\"));\n    if (url.origin !== \"https://claude.ai\") return null;\n    const match = url.pathname.match(/^\\/chat\\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\\/?$/i);\n    if (!match) return null;\n    const conversationId = match[1].toLowerCase();\n    return {\n      site: \"claude\",\n      conversation_id: conversationId,\n      project_id: null,\n      convKey: `${url.origin}/chat/${conversationId}`,\n    };\n  } catch (_) {\n    return null;\n  }\n}\n\nfunction grokConversationInfo(rawUrl) {\n  try {\n    const url = new URL(String(rawUrl || \"\"));\n    if (url.origin !== \"https://grok.com\") return null;\n    const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;\n    const directMatch = url.pathname.match(/^\\/(c|bot)\\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\\/?$/i);\n    if (directMatch) {\n      const prefix = directMatch[1].toLowerCase();\n      const conversationId = directMatch[2].toLowerCase();\n      return {\n        site: \"grok\",\n        conversation_id: conversationId,\n        project_id: null,\n        convKey: `${url.origin}/${prefix}/${conversationId}`,\n      };\n    }\n\n    const projectMatch = url.pathname.match(/^\\/project\\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\\/?$/i);\n    const chatValues = url.searchParams.getAll(\"chat\");\n    if (!projectMatch || chatValues.length !== 1 || !uuid.test(chatValues[0])) return null;\n    const projectId = projectMatch[1].toLowerCase();\n    const conversationId = chatValues[0].toLowerCase();\n    return {\n      site: \"grok\",\n      conversation_id: conversationId,\n      project_id: projectId,\n      pageKey: providerProjectPageKey(\"grok\", projectId),\n      convKey: `${url.origin}/project/${projectId}?chat=${conversationId}`,\n    };\n  } catch (_) {\n    return null;\n  }\n}\n\nfunction browserConversationInfo(provider, rawUrl) {\n  if (provider === \"chatgpt\") return chatGptConversationInfo(rawUrl);\n  if (provider === \"gemini\") return geminiConversationInfo(rawUrl);\n  if (provider === \"claude\") return claudeConversationInfo(rawUrl);\n  if (provider === \"grok\") return grokConversationInfo(rawUrl);\n  return null;\n}\n";
const BASELINE_OBSERVE = "async function observeBrowserConversation({\n  provider,\n  tabId,\n  convKey,\n  pageInfo,\n  accountNativeIdentity,\n  accountDisplayLabel = null,\n  projects = [],\n  reservationRef = null,\n}) {\n  if (!tabId || !pageInfo || !accountNativeIdentity) return null;\n  if (![\"chatgpt\", \"gemini\", \"claude\", \"grok\"].includes(provider)) return null;\n  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();\n  if (!endpoint?.endpoint_ref) return null;\n  const profileSeed = await getOrCreateBrowserProfileSeed();\n  const capabilities = browserProviderCapabilities(provider);\n  const observationGeneration = await getBrowserObservationGeneration(provider, capabilities);\n  await postBrowserRegistry({\n    operation: \"provider.observe\",\n    profile_seed: profileSeed,\n    endpoint_ref: endpoint.endpoint_ref,\n    provider,\n    adapter_protocol_version: 1,\n    observation_generation: observationGeneration,\n    capabilities,\n    observed_at: Date.now(),\n  });\n  let accountLaunchUrl = null;\n  try { accountLaunchUrl = new URL(String(convKey || pageInfo.convKey || \"\")).origin; } catch (_) {}\n  const account = await postBrowserRegistry({\n    operation: \"resource.observe\",\n    profile_seed: profileSeed,\n    endpoint_ref: endpoint.endpoint_ref,\n    provider,\n    kind: \"account\",\n    parent_ref: null,\n    native_identity: accountNativeIdentity,\n    display_label: accountDisplayLabel,\n    canonical_url: accountLaunchUrl,\n    observation_generation: observationGeneration,\n    observed_at: Date.now(),\n  });\n  let parentRef = account.resource?.resource_ref || null;\n  let spaceRef = null;\n  const observedSpaces = new Map();\n  if (provider === \"chatgpt\" && parentRef) {\n    for (const project of Array.isArray(projects) ? projects.slice(0, 100) : []) {\n      const projectId = typeof project?.id === \"string\" ? project.id.trim() : \"\";\n      const projectName = typeof project?.name === \"string\" ? project.name.trim() : \"\";\n      if (!/^g-p-[A-Za-z0-9_-]+$/.test(projectId) || !projectName || observedSpaces.has(projectId)) continue;\n      const observed = await postBrowserRegistry({\n        operation: \"resource.observe\",\n        profile_seed: profileSeed,\n        endpoint_ref: endpoint.endpoint_ref,\n        provider,\n        kind: \"space\",\n        parent_ref: parentRef,\n        native_identity: projectId,\n        display_label: projectName,\n        canonical_url: `https://chatgpt.com/g/${encodeURIComponent(projectId)}/project`,\n        observation_generation: observationGeneration,\n        observed_at: Date.now(),\n      });\n      const ref = observed.resource?.resource_ref || null;\n      if (ref) observedSpaces.set(projectId, ref);\n    }\n  }\n  if (pageInfo.project_id && parentRef) {\n    spaceRef = observedSpaces.get(pageInfo.project_id) || null;\n    if (!spaceRef) {\n      const space = await postBrowserRegistry({\n        operation: \"resource.observe\",\n        profile_seed: profileSeed,\n        endpoint_ref: endpoint.endpoint_ref,\n        provider,\n        kind: \"space\",\n        parent_ref: parentRef,\n        native_identity: pageInfo.project_id,\n        display_label: pageInfo.project_name || null,\n        canonical_url: pageInfo.project_launch_url || pageInfo.project_key || pageInfo.pageKey || null,\n        observation_generation: observationGeneration,\n        observed_at: Date.now(),\n      });\n      spaceRef = space.resource?.resource_ref || null;\n    }\n    parentRef = spaceRef || parentRef;\n  }\n  if (!parentRef) return null;\n  browserTabScopes.set(tabId, {\n    provider,\n    accountRef: account.resource?.resource_ref || null,\n    spaceRef,\n    projectId: pageInfo.project_id || null,\n    projectName: pageInfo.project_name || null,\n    accountDisplay: accountDisplayLabel,\n    observationGeneration,\n    lastSeenAt: Date.now(),\n  });\n  if (!pageInfo.conversation_id) {\n    return {\n      sessionRef: null,\n      observationGeneration,\n      accountRef: account.resource?.resource_ref || null,\n      spaceRef,\n    };\n  }\n  const session = await postBrowserRegistry({\n    operation: \"resource.observe\",\n    profile_seed: profileSeed,\n    endpoint_ref: endpoint.endpoint_ref,\n    provider,\n    kind: \"session\",\n    parent_ref: parentRef,\n    native_identity: pageInfo.conversation_id,\n    display_label: null,\n    canonical_url: pageInfo.convKey,\n    reservation_ref: reservationRef,\n    observation_generation: observationGeneration,\n    observed_at: Date.now(),\n  });\n  const sessionRef = session.resource?.resource_ref || null;\n  if (!sessionRef) return null;\n  browserSessionTargets.set(sessionRef, {\n    provider,\n    tabId,\n    convKey,\n    conversationId: pageInfo.conversation_id,\n    projectId: pageInfo.project_id || null,\n    observationGeneration,\n    accountRef: account.resource?.resource_ref || null,\n    spaceRef,\n    lastSeenAt: Date.now(),\n  });\n  return {\n    sessionRef,\n    observationGeneration,\n    pendingDispatch: session.pending_dispatch || null,\n    accountRef: account.resource?.resource_ref || null,\n    spaceRef,\n  };\n}\n";
const BASELINE_RECOVERY = "async function recoverOpenChatGptBrowserRegistry() {\n  let tabs = [];\n  try {\n    tabs = await chrome.tabs.query({\n      url: [\"*://chatgpt.com/*\", \"*://claude.ai/*\", \"*://grok.com/*\"],\n    });\n  } catch (_) {\n    return { observed: 0 };\n  }\n  let observed = 0;\n  for (const tab of tabs) {\n    if (!tab?.id) continue;\n    try {\n      // The opaque page-identity handshake is the only recovery trigger here,\n      // with an explicit refresh so an already-registered tab that still holds\n      // a previous generation's opaque refs re-runs the content-side\n      // registerCurrentConversation(\"identity-recovery\"). That ordinary content\n      // registration is the single identity source and publishes\n      // provider/account/space/session facts through h2w_register. Background\n      // never receives raw account identity on this handshake and does not\n      // implement a second identity source.\n      const pageInfo = await conversationInfoForTab(tab.id, { refreshObservation: true });\n      if ([\"chatgpt\", \"claude\", \"grok\"].includes(pageInfo?.site) && pageInfo?.convKey) observed += 1;\n    } catch (error) {\n      callLog(\"browser registry recovery failed:\", error?.message || String(error));\n    }\n  }\n  return { observed };\n}\n";
const BASELINE_REGISTER = "  if (msg?.type === \"h2w_register\") {\n    void (async () => {\n      await configReady;\n      const rawRegisteringSite = String(msg.site || \"\").trim();\n      const registeringSite = rawRegisteringSite === \"claude.ai\" ? \"claude\" : rawRegisteringSite;\n      if ([\"z.ai\", \"deepseek\", \"gemini\"].includes(registeringSite) && !experimentalSiteEnabled(registeringSite)) {\n        sendResponse({ ok: false, error: \"experimental-site-disabled\" });\n        return;\n      }\n      if (registeringSite === \"grok\"\n          && !await hasHostPermission(SUPPORTED_SITE_PERMISSION_PATTERNS.grok)) {\n        sendResponse({ ok: false, error: \"site-access-disabled\" });\n        return;\n      }\n      let bindings = await loadBindings();\n      const rawPageInfo = registeringSite === \"chatgpt\"\n        ? conversationInfoFromSupportedUrl(msg.url || msg.convKey)\n        : (browserConversationInfo(registeringSite, msg.url || msg.convKey)\n          || conversationInfoFromSupportedUrl(msg.url || msg.convKey));\n      const rawCurrentProjectId = String(msg.browserCurrentProjectId || \"\").trim();\n      const currentProjectId = registeringSite === \"chatgpt\"\n        ? (/^g-p-[A-Za-z0-9_-]+$/.test(rawCurrentProjectId) ? rawCurrentProjectId : null)\n        : (providerProjectPageKey(registeringSite, rawCurrentProjectId)\n          ? rawCurrentProjectId.toLowerCase()\n          : null);\n      const currentProjectName = String(msg.browserCurrentProjectName || \"\").trim() || null;\n      const browserAppKeywords = registeringSite === \"chatgpt\"\n        ? observedAppKeywords(msg.browserAppKeywords)\n        : [];\n      let pageInfo = rawPageInfo;\n      if (pageInfo && currentProjectId) {\n        if (pageInfo.project_id\n            && String(pageInfo.project_id).toLowerCase() !== String(currentProjectId).toLowerCase()) {\n          sendResponse({ ok: false, error: \"project_identity_mismatch\" });\n          return;\n        }\n        const projectKey = providerProjectPageKey(registeringSite, currentProjectId);\n        pageInfo = {\n          ...pageInfo,\n          project_id: currentProjectId,\n          project_name: currentProjectName || pageInfo.project_name || null,\n          ...(registeringSite === \"chatgpt\"\n            ? { project_key: projectKey, project_launch_url: `${projectKey}/project` }\n            : { pageKey: projectKey }),\n        };\n      }\n      const browserPageInfo = [\"chatgpt\", \"gemini\", \"claude\", \"grok\"].includes(registeringSite)\n        ? pageInfo\n        : browserConversationInfo(registeringSite, msg.url || msg.convKey);\n      // #786: a provisional `local-chatgpt:<uuid>` route is not a provider\n      // conversation identity. ChatGPT's adapter already refuses to derive a\n      // conversation key from it, so refuse it here too: a provisional id must\n      // never register a browser session, hold a source turn, or become a\n      // canonical source/target for a dispatch.\n      if (registeringSite === \"chatgpt\"\n          && /^local-chatgpt(?::|%3a)/i.test(String(browserPageInfo?.conversation_id || \"\"))) {\n        sendResponse({ ok: false, error: \"provisional_conversation_identity\" });\n        return;\n      }\n      const accountNativeIdentity = String(msg.accountNativeIdentity || \"\").trim();\n      const accountDisplayLabel = formatPlatformAccountDisplay(\n        registeringSite,\n        String(msg.accountDisplayEmail || \"\"),\n      );\n      if (registeringSite === \"chatgpt\" && sender.tab?.id && !accountNativeIdentity) {\n        browserTabScopes.delete(sender.tab.id);\n        for (const [sessionRef, target] of browserSessionTargets) {\n          if (target?.tabId === sender.tab.id) browserSessionTargets.delete(sessionRef);\n        }\n      }\n      let browserObservation = null;\n      if (browserPageInfo && sender.tab?.id && accountNativeIdentity) {\n        const observationInput = {\n          provider: browserPageInfo.site,\n          tabId: sender.tab.id,\n          convKey: String(msg.convKey || \"\"),\n          pageInfo: browserPageInfo,\n          accountNativeIdentity,\n          accountDisplayLabel,\n          projects: Array.isArray(msg.browserProjects) ? msg.browserProjects : [],\n          reservationRef: String(msg.browserSessionReservationRef || \"\").trim() || null,\n        };\n        try {\n          browserObservation = await observeBrowserConversation(observationInput);\n        } catch (error) {\n          const code = error?.message || String(error);\n          const terminalReservationError = observationInput.reservationRef && [\n            \"browser_session_reservation_not_found\",\n            \"browser_session_reservation_not_pending\",\n            \"browser_session_reservation_expired\",\n            \"stale_capability_generation\",\n          ].includes(code);\n          if (terminalReservationError) {\n            try {\n              browserObservation = await observeBrowserConversation({\n                ...observationInput,\n                reservationRef: null,\n              });\n            } catch (retryError) {\n              callLog(\"browser observation failed:\", retryError?.message || String(retryError));\n            }\n          } else {\n            callLog(\"browser observation failed:\", code);\n          }\n        }\n      }\n      // #786: this registration is the Runtime's confirmation that the exact\n      // conversation's browser session exists. A first turn rejected before\n      // that session existed is replayed here, once, with its original evidence\n      // — never a provider resend. Nothing is held in the common case, so this\n      // resolves without a network call.\n      if (browserObservation?.sessionRef && sender.tab?.id) {\n        await replayHeldSourceTurn({\n          tabId: sender.tab.id,\n          convKey: browserPageInfo?.convKey || pageInfo?.convKey || String(msg.convKey || \"\"),\n        });\n      }\n      let matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey);\n      if (!matched.length && sender.tab?.id) {\n        if (pageInfo?.site === \"chatgpt\") {\n          const migration = await migrateChatGptRootBindingState(\n            bindings,\n            String(msg.convKey || \"\"),\n            msg.url || sender.tab?.url || null,\n            sender.tab.id,\n          );\n          if (migration.migrated) {\n            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey);\n          }\n        } else if (![\"gemini\", \"claude\", \"grok\"].includes(registeringSite)) {\n          const migration = await migrateZaiRootConversationState(\n            bindings,\n            String(msg.convKey || \"\"),\n            msg.url || sender.tab?.url || null,\n            sender.tab.id,\n          );\n          if (migration.migrated) {\n            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey);\n          }\n        }\n      }\n      // A conversation that is not bound yet can still own a local task: the\n      // Runtime tags that task with this conversation's own browser session ref\n      // as parent_session_ref. Watch the exact session the Runtime just reported\n      // so the task's workspace can be bound before the task turns terminal.\n      if (!matched.length && browserObservation?.sessionRef && sender.tab?.id) {\n        const registerBindingKey = bindingKeyForConversationInfo(pageInfo, msg.convKey);\n        const watch = await noteAutoBindWatch({\n          sessionRef: browserObservation.sessionRef,\n          convKey: pageInfo?.convKey || String(msg.convKey || \"\"),\n          bindingKey: registerBindingKey,\n          pageInfo,\n          tabId: sender.tab.id,\n          tabUrl: msg.url || sender.tab?.url || null,\n          generation: browserObservation.observationGeneration,\n          accountRef: browserObservation.accountRef,\n          site: pageInfo?.site || registeringSite,\n        });\n        if (watch) {\n          const autoBound = await autoBindWatchedSession(watch, \"register\");\n          if (autoBound?.created?.length) {\n            bindings = await loadBindings();\n            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey);\n            await forgetAutoBindWatch(watch.browser_session_ref, \"auto-bound\");\n          }\n        }\n      }\n      if (matched.length) {\n        if (pageInfo?.project_id && pageInfo?.conversation_id && sender.tab?.id) {\n          await adoptProjectConversationTarget(\n            bindings,\n            matched,\n            pageInfo,\n            sender.tab.id,\n            msg.url || sender.tab?.url || null,\n          );\n        }\n        for (const entry of matched) {\n          const b = bindings[entry.storeKey];\n          if (!b) continue;\n          if (browserObservation?.accountRef) b.browser_account_ref = browserObservation.accountRef;\n          if (browserObservation?.spaceRef) b.browser_space_ref = browserObservation.spaceRef;\n          if (browserObservation?.sessionRef) b.browser_session_ref = browserObservation.sessionRef;\n          if (!normalizeAppKeyword(b.herdr_app_keyword) && browserAppKeywords.length === 1) {\n            b.herdr_app_keyword = browserAppKeywords[0];\n          }\n          if (Number.isSafeInteger(browserObservation?.observationGeneration)\n              && browserObservation.observationGeneration > 0) {\n            b.browser_generation = browserObservation.observationGeneration;\n          }\n          if (!isProjectScopedBinding(b)) {\n            b.tabId = sender.tab?.id;\n            b.tabUrl = msg.url || sender.tab?.url;\n            b.execution_state = await protectBoundTab(b.tabId);\n          }\n          b.last_seen_at = Date.now();\n        }\n        ensurePushStream(bindings);\n        await saveBindings(bindings);\n        const first = matched[0];\n        const firstBinding = bindings[first.storeKey] || first;\n        sendResponse({\n          bound: true,\n          workspace_id: firstBinding.workspace_id || normalizeWorkspaceId(firstBinding),\n          workspace_label: firstBinding.workspace_label || null,\n          pane: firstBinding.pane,\n          status: firstBinding.status || null,\n          bindings: matched.map((b) => bindingView(bindings[b.storeKey] || b)),\n          browser_session_ref: browserObservation?.sessionRef || null,\n          herdr_app_keyword: normalizeAppKeyword(firstBinding.herdr_app_keyword),\n          browser_pending_dispatch: browserObservation?.pendingDispatch || null,\n          browser_generation: browserObservation?.observationGeneration || null,\n          browser_account_ref: browserObservation?.accountRef || null,\n          browser_space_ref: browserObservation?.spaceRef || null,\n        });\n      } else {\n        sendResponse({\n          bound: false,\n          browser_session_ref: browserObservation?.sessionRef || null,\n          herdr_app_keyword: null,\n          browser_pending_dispatch: browserObservation?.pendingDispatch || null,\n          browser_generation: browserObservation?.observationGeneration || null,\n          browser_account_ref: browserObservation?.accountRef || null,\n          browser_space_ref: browserObservation?.spaceRef || null,\n        });\n      }\n    })();\n    return true;\n  }";

export function createBaselineHarness(options = {}) {
  const {
    cfg = {},
    hasHostPermission: customHasHostPermission = null,
    permissions = [],
    tabs = [],
    conversationInfoByTab = {},
    registerLocalBrowserEndpoint: customRegisterLocalBrowserEndpoint = null,
    scripting = null,
    reloadOpenTabsAfterDynamicRegistration: customReload = null,
    loadBindings = async () => ({}),
    saveBindings = async () => {},
    bindingsForPageInfo = () => [],
    migrateChatGptRootBindingState = async () => ({ migrated: false }),
    migrateZaiRootConversationState = async () => ({ migrated: false }),
    formatPlatformAccountDisplay = (_site, email) => email || null,
    observedAppKeywords = () => [],
    noteAutoBindWatch = async () => null,
    autoBindWatchedSession = async () => null,
    forgetAutoBindWatch = async () => {},
    adoptProjectConversationTarget = async () => {},
    isProjectScopedBinding = () => false,
    protectBoundTab = async () => null,
    ensurePushStream = () => {},
    bindingView = (b) => b,
    normalizeWorkspaceId = (b) => b?.workspace_id || null,
    normalizeAppKeyword = (k) => k || null,
    bindingKeyForConversationInfo = (p, c) => p?.convKey || c || null,
    replayHeldSourceTurn = async () => {},
  } = options;

  const granted = new Set(permissions);
  const queryCalls = [];
  const reloadCalls = [];
  const chrome = {
    tabs: {
      async query(spec) {
        queryCalls.push(spec);
        return tabs;
      },
    },
    ...(scripting ? { scripting } : {}),
  };
  const CFG = {
    experimentalZAiEnabled: false,
    experimentalDeepSeekEnabled: false,
    experimentalGeminiEnabled: false,
    ...cfg,
  };
  const hasHostPermission = customHasHostPermission || (async (pattern) => granted.has(pattern));
  const conversationInfoForTab = async (tabId) => conversationInfoByTab[tabId] || null;
  const callLog = () => {};
  const registerLocalBrowserEndpoint = customRegisterLocalBrowserEndpoint || (async () => null);
  const reloadOpenTabsAfterDynamicRegistration = customReload || (async (site, matches) => {
    reloadCalls.push({ site, matches });
  });
  const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
  const browserProviderCapabilities = () => ({});
  const getBrowserObservationGeneration = async () => 1;
  const postBrowserRegistry = async () => ({});
  const browserEndpoint = null;
  const browserTabScopes = new Map();
  const browserSessionTargets = new Map();
  const configReady = Promise.resolve();

  const api = new Function(
    "chatGptConversationInfo",
    "conversationInfoFromSupportedUrl",
    "CFG",
    "hasHostPermission",
    "chrome",
    "conversationInfoForTab",
    "callLog",
    "registerLocalBrowserEndpoint",
    "reloadOpenTabsAfterDynamicRegistration",
    "getOrCreateBrowserProfileSeed",
    "browserProviderCapabilities",
    "getBrowserObservationGeneration",
    "postBrowserRegistry",
    "browserEndpoint",
    "browserTabScopes",
    "browserSessionTargets",
    "configReady",
    "loadBindings",
    "saveBindings",
    "bindingsForPageInfo",
    "migrateChatGptRootBindingState",
    "migrateZaiRootConversationState",
    "formatPlatformAccountDisplay",
    "observedAppKeywords",
    "noteAutoBindWatch",
    "autoBindWatchedSession",
    "forgetAutoBindWatch",
    "adoptProjectConversationTarget",
    "isProjectScopedBinding",
    "protectBoundTab",
    "ensurePushStream",
    "bindingView",
    "normalizeWorkspaceId",
    "normalizeAppKeyword",
    "bindingKeyForConversationInfo",
    "replayHeldSourceTurn",
    `
    ${BASELINE_CONSTANTS}
    ${BASELINE_TAB_URLS}
    ${BASELINE_SYNC}
    ${BASELINE_URL_PARSERS}
    ${BASELINE_CONV_PARSERS}
    ${BASELINE_OBSERVE}
    ${BASELINE_RECOVERY}
    async function dispatchRegister(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        ${BASELINE_REGISTER}
      });
    }
    return {
      CORE_TAB_URLS,
      EXPERIMENTAL_TAB_URLS,
      EXPERIMENTAL_SITE_PERMISSION_PATTERNS,
      SUPPORTED_DYNAMIC_TAB_URLS,
      SUPPORTED_SITE_PERMISSION_PATTERNS,
      EXPERIMENTAL_CONTENT_SCRIPTS,
      SUPPORTED_DYNAMIC_CONTENT_SCRIPTS,
      RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS,
      experimentalSiteEnabled,
      activeH2WTabUrls,
      activeH2WTabUrlsForProvider,
      syncExperimentalContentScripts,
      syncSupportedContentScripts,
      syncDynamicContentScripts,
      browserConversationInfoFromSupportedUrl,
      providerProjectPageKey,
      browserProjectPageInfoFromSupportedUrl,
      browserSiteHomeInfoFromSupportedUrl,
      browserPageContextInfoFromSupportedUrl,
      browserConversationInfo,
      observeBrowserConversation,
      recoverOpenChatGptBrowserRegistry,
      dispatchRegister,
    };
    `,
  )(
    chatGptConversationInfo,
    conversationInfoFromSupportedUrl,
    CFG,
    hasHostPermission,
    chrome,
    conversationInfoForTab,
    callLog,
    registerLocalBrowserEndpoint,
    reloadOpenTabsAfterDynamicRegistration,
    getOrCreateBrowserProfileSeed,
    browserProviderCapabilities,
    getBrowserObservationGeneration,
    postBrowserRegistry,
    browserEndpoint,
    browserTabScopes,
    browserSessionTargets,
    configReady,
    loadBindings,
    saveBindings,
    bindingsForPageInfo,
    migrateChatGptRootBindingState,
    migrateZaiRootConversationState,
    formatPlatformAccountDisplay,
    observedAppKeywords,
    noteAutoBindWatch,
    autoBindWatchedSession,
    forgetAutoBindWatch,
    adoptProjectConversationTarget,
    isProjectScopedBinding,
    protectBoundTab,
    ensurePushStream,
    bindingView,
    normalizeWorkspaceId,
    normalizeAppKeyword,
    bindingKeyForConversationInfo,
    replayHeldSourceTurn,
  );

  return { api, CFG, queryCalls, reloadCalls };
}
