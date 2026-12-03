// injector/chatgpt.js — chatgpt.com wake-up adapter
// Composer layouts: legacy #prompt-textarea and the id-less Project ProseMirror textbox.
//   - send button: button[data-testid="send-button"]
//   - insertion: MAIN-world execCommand insertText commits to the ProseMirror model
const CHATGPT_ADAPTER_CAPABILITIES = Object.freeze({
  browserActuation: true,
  stopGeneration: true,
  sessionCreate: true,
  sessionOpen: true,
  // Archive capability bits: wake.js gates `browser_session.archive` and
  // `archive_status` on these instead of a provider-name check, so another
  // provider can declare them once its own archive path exists.
  sessionArchive: true,
  sessionArchiveStatus: true,
  titleProjection: true,
  chatModeGuard: true,
});
const CHATGPT_ADAPTER_POLICY = Object.freeze({
  experimentalStorageFlag: null,
  operationalHud: true,
  submitAckTimeoutMs: 8000,
  jsonBridge: false,
});

class ChatGPTAdapter extends BaseAdapter {
  get name() { return "chatgpt"; }
  get capabilities() { return CHATGPT_ADAPTER_CAPABILITIES; }
  get policy() { return CHATGPT_ADAPTER_POLICY; }
  get needsMainWorldInsert() { return true; }

  getVisibleModeRadio(pattern) {
    return [...document.querySelectorAll('button[role="radio"]')].find((button) => {
      if (!this.elementVisible(button)) return false;
      const rect = button.getBoundingClientRect();
      const label = String(button.innerText || button.textContent || "").replace(/\s+/g, " ").trim();
      return rect.width > 0 && rect.height > 0 && pattern.test(label);
    }) || null;
  }

  async prepareBrowserActuation() {
    const chat = this.getVisibleModeRadio(/^(?:聊天|Chat|チャット)$/i);
    const work = this.getVisibleModeRadio(/^(?:工作|Work|作業)$/i);
    if (!chat && !work) return { ok: true, switched: false };
    if (!chat || !work) return { ok: false, error: "chat_mode_ambiguous" };
    if (chat.getAttribute("aria-checked") === "true") {
      return { ok: true, switched: false };
    }
    if (work.getAttribute("aria-checked") !== "true") {
      return { ok: false, error: "chat_mode_ambiguous" };
    }
    try {
      chat.click();
    } catch (_) {
      return { ok: false, error: "chat_mode_switch_failed" };
    }
    const deadline = Date.now() + 3000;
    do {
      if (chat.getAttribute("aria-checked") === "true"
          && work.getAttribute("aria-checked") === "false") {
        return { ok: true, switched: true };
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    } while (Date.now() < deadline);
    return { ok: false, error: "chat_mode_switch_timeout" };
  }

  displayEmailFromPayload(payload) {
    const raw = payload?.email || payload?.user?.email || payload?.account?.email || payload?.email_address || null;
    const email = typeof raw === "string" ? raw.trim().toLowerCase() : "";
    return /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/.test(email) ? email : null;
  }

  // Bounded cooldown for authenticated account-identity probes. ChatGPT answers
  // identity reads with HTTP 429 when the account is throttled, and account
  // registration observations can repeat, so a throttled probe must stop both
  // authenticated endpoints instead of retrying them. Only timing state is kept;
  // no payload, identifier, or token is ever logged or stored.
  noteAccountIdentity429(response) {
    const retryAfter = Number.parseInt(response?.headers?.get?.("retry-after") || "", 10);
    const boundedRetryAfterMs = Number.isSafeInteger(retryAfter)
      && retryAfter >= 0 && retryAfter <= 86_400 ? retryAfter * 1000 : 0;
    this._accountIdentity429Count = Math.min(8, (this._accountIdentity429Count || 0) + 1);
    const policyMs = Math.min(120_000, 30_000 * (2 ** Math.min(2, this._accountIdentity429Count - 1)));
    this._accountIdentity429Until = Math.max(
      this._accountIdentity429Until || 0,
      Date.now() + Math.max(30_000, policyMs, boundedRetryAfterMs),
    );
  }

  async getAccountNativeIdentity(timeoutMs = 1500) {
    return (await this.getAccountObservation(timeoutMs))?.nativeIdentity ?? null;
  }

  // #847: the two authenticated endpoints answer in more than one ID namespace.
  // /me answers a user id, while a ChatGPT session can carry a workspace/account
  // `id` beside `user.id` and `account.id`; a Project/workspace route (the
  // `/g/g-p-…` surface) is where that extra top-level id appears. These helpers
  // keep the namespaces apart and describe the observed shape with presence /
  // equality facts only: no id, email, account, token or raw payload ever leaves
  // getAccountObservation() through them.
  accountIdFacts(payload) {
    const read = (value) => (typeof value === "string" ? value.trim() : "");
    return {
      userId: read(payload?.user?.id),
      topLevelId: read(payload?.id),
      accountId: read(payload?.account?.id),
      email: this.displayEmailFromPayload(payload),
    };
  }

  // A user-namespace id only. A top-level id that mirrors `account.id` belongs to
  // the workspace/account namespace and must never stand in for a user id, and
  // `account.id` itself is never promoted to the account identity.
  accountUserId(facts) {
    if (facts?.userId) return facts.userId;
    if (facts?.topLevelId && facts.topLevelId !== facts.accountId) return facts.topLevelId;
    return "";
  }

  accountEmailProof(meEmail, sessionEmail) {
    if (meEmail && sessionEmail) return meEmail === sessionEmail ? "emails_match" : "emails_differ";
    if (meEmail) return "session_email_missing";
    if (sessionEmail) return "me_email_missing";
    return "both_emails_missing";
  }

  // Bounded, redacted identity shape. Finite codes only: presence of each
  // namespace form plus the comparison result, so a refused registration tells
  // the operator which payload shape produced it without exposing any identifier.
  // #847's recorded enum pair can be produced by three different payload bodies
  // (the session top-level id shadowing user.id, a workspace-only session, or two
  // genuinely different user ids), so these codes are what distinguishes them.
  accountIdentityShape(me, session) {
    const meUserId = this.accountUserId(me);
    const sessionUserId = this.accountUserId(session);
    const topLevelId = session?.topLevelId || "";
    return {
      me_user_id: meUserId ? "me_user_id_present" : "me_user_id_absent",
      session_user_id: sessionUserId ? "session_user_id_present" : "session_user_id_absent",
      session_top_id: !topLevelId
        ? "session_top_id_absent"
        : (session?.accountId && topLevelId === session.accountId
          ? "session_top_id_equals_account" : "session_top_id_differs_from_account"),
      id_comparison: meUserId && sessionUserId
        ? (meUserId === sessionUserId ? "user_ids_match" : "user_ids_differ")
        : (meUserId || sessionUserId ? "single_user_id_present" : "no_user_id_present"),
      me_account_id: me?.accountId ? "me_account_id_present" : "me_account_id_absent",
    };
  }

  // One authenticated observation of the signed-in account. The two provider
  // endpoints are cross-checked instead of trusting the first response: an old
  // tab can retain the former account's /me payload after an account switch.
  // Only the identity/email facts and a fixed diagnostic vocabulary leave this
  // method; raw payloads, IDs and tokens never reach the extension host.
  async getAccountObservation(timeoutMs = 1500) {
    // The cooldown lives on the shared observation entrypoint so every caller
    // (identity probes and registration observations alike) is gated by it.
    if (Date.now() < (this._accountIdentity429Until || 0)) {
      return { nativeIdentity: null, email: null };
    }
    const facts = { "/backend-api/me": null, "/api/auth/session": null };
    let sessionAccessToken = "";
    for (const url of ["/backend-api/me", "/api/auth/session"]) {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), timeoutMs);
      try {
        const response = await fetch(url, {
          method: "GET",
          credentials: "include",
          cache: "no-store",
          headers: { accept: "application/json" },
          signal: controller.signal,
        });
        if (response.status === 429) {
          // A throttled probe stops here: the cooldown covers both
          // authenticated endpoints. The neutral observation keeps the
          // `{nativeIdentity, email}` contract every caller reads.
          this.noteAccountIdentity429(response);
          return { nativeIdentity: null, email: null };
        }
        if (!response.ok) continue;
        this._accountIdentity429Count = 0;
        const payload = await response.json();
        facts[url] = this.accountIdFacts(payload);
        if (url === "/api/auth/session" && typeof payload?.accessToken === "string") {
          sessionAccessToken = payload.accessToken.trim();
        }
      } catch (_) {
      } finally {
        clearTimeout(timer);
      }
    }
    const me = facts["/backend-api/me"];
    const session = facts["/api/auth/session"];
    const shape = this.accountIdentityShape(me, session);
    const meUserId = this.accountUserId(me);
    const sessionUserId = this.accountUserId(session);
    const meEmail = me?.email || null;
    const sessionEmail = session?.email || null;
    const emailProof = this.accountEmailProof(meEmail, sessionEmail);
    const emailConflict = emailProof === "emails_differ";
    // Canonical display email: the session's, else the /me one. It is display
    // state only and never an identity source.
    const agreedEmail = sessionEmail || meEmail;
    // An accepted observation keeps the historical {nativeIdentity, email}
    // contract: the redacted shape is a refusal diagnostic only.
    const accept = (nativeIdentity, extra = {}) => {
      this._accountIdentity429Count = 0;
      return { nativeIdentity, email: agreedEmail, ...extra };
    };

    // Neither endpoint names a user-namespace id: there is nothing to register.
    if (!meUserId && !sessionUserId) {
      return {
        nativeIdentity: null,
        email: null,
        idShape: shape,
        reason: "authenticated_identity_unavailable",
      };
    }
    if (!meUserId || !sessionUserId) {
      // Exactly one endpoint names a user id.
      //
      // When the OTHER endpoint answered only in a different namespace (its
      // workspace/account id, or a top-level id that mirrors it), it is NOT
      // dropped from the cross-check: dropping it would let a stale /me user id
      // from the previous account be published whenever the session payload
      // named its workspace instead of a user. Accept only on a positive
      // same-account proof (both endpoints agree on account.id); anything weaker
      // stays fail-closed and is reported through the redacted shape codes so the
      // next provider-side UAT can name the exact payload. Neither read is
      // workspace-scoped - this repo sends no account-selection header on
      // /backend-api/me or /api/auth/session - so a Project tab can legitimately
      // observe two different workspace user ids and account.id agreement is the
      // only same-account proof available without inventing that provider header.
      const otherFacts = meUserId ? session : me;
      const otherAnswered = Boolean(otherFacts);
      if (!otherAnswered) {
        // The other authenticated endpoint did not answer or exposed no id at
        // all. Keep the historical single-source fallback: the session user id
        // wins, else the /me user id.
        if (emailConflict) {
          return { nativeIdentity: null, email: null, idShape: shape, reason: "email_conflict" };
        }
        return accept(sessionUserId || meUserId);
      }
      const sharedAccountId = Boolean(
        me?.accountId && session?.accountId && me.accountId === session.accountId,
      );
      if (!sharedAccountId || emailConflict) {
        return {
          nativeIdentity: null,
          email: null,
          idShape: shape,
          reason: sharedAccountId ? "email_conflict" : "native_id_unconfirmed_namespace",
          idRelation: "not_observed",
          emailProof,
          bearerRelation: "not_observed",
        };
      }
      return accept(meUserId || sessionUserId, { identityVerification: "account_id_agreement" });
    }
    if (meUserId === sessionUserId) {
      if (emailConflict) {
        return { nativeIdentity: null, email: null, idShape: shape, reason: "email_conflict" };
      }
      return accept(meUserId);
    }

    // Two different user-namespace ids: a genuine account switch, or a stale
    // cookie /me after a switch. Report only bounded comparisons.
    const reason = meEmail && sessionEmail
      ? (emailProof === "emails_match"
        ? "native_id_conflict_matching_email" : "native_id_conflict_different_email")
      : "native_id_conflict_unverified_email";
    const idRelation = session.accountId
      ? (meUserId === session.accountId
        ? "me_matches_session_account_id" : "me_differs_session_user_and_account_id")
      : "me_differs_session_user_without_account_id";
    let bearerRelation = "bearer_token_unavailable";
    // Probe only after conflicting cookie-authenticated responses. The bearer
    // token remains in this page's memory and never enters a background message,
    // log, Registry record or diagnostic payload.
    if (sessionAccessToken) {
      const now = Date.now();
      const cached = this._bearerIdentityProbe;
      if (cached && cached.meId === meUserId
          && cached.sessionUserId === sessionUserId
          && cached.sessionAccountId === session.accountId
          && now - cached.checkedAt < 30_000) {
        bearerRelation = cached.relation;
      } else {
        const bearerController = new AbortController();
        const bearerTimer = setTimeout(() => bearerController.abort(), timeoutMs);
        try {
          const verified = await fetch("/backend-api/me", {
            method: "GET",
            credentials: "include",
            cache: "no-store",
            headers: {
              accept: "application/json",
              authorization: `Bearer ${sessionAccessToken}`,
            },
            signal: bearerController.signal,
          });
          if (!verified.ok) {
            // A throttled bearer probe arms the same cooldown: the account is
            // rate limited on both authenticated paths, so the next observation
            // must not immediately re-read either endpoint.
            if (verified.status === 429) this.noteAccountIdentity429(verified);
            bearerRelation = verified.status === 401 || verified.status === 403
              ? "bearer_not_authorized" : verified.status === 429
                ? "bearer_rate_limited" : "bearer_response_unavailable";
          } else {
            // The bearer re-read is the same authenticated endpoint, so it is
            // read through the same namespace-aware extraction: a workspace-shaped
            // top-level id can never be mistaken for the session user.
            const bearerId = this.accountUserId(this.accountIdFacts(await verified.json()));
            bearerRelation = !bearerId ? "bearer_identity_missing"
              : bearerId === sessionUserId ? "bearer_matches_session_user"
              : bearerId === session.accountId ? "bearer_matches_session_account"
              : bearerId === meUserId ? "bearer_matches_cookie_me"
              : "bearer_differs_from_session";
          }
        } catch (_) {
          bearerRelation = "bearer_network_unavailable";
        } finally {
          clearTimeout(bearerTimer);
        }
        this._bearerIdentityProbe = {
          meId: meUserId,
          sessionUserId,
          sessionAccountId: session.accountId,
          relation: bearerRelation,
          checkedAt: now,
        };
      }
    }
    // The cookie-backed /me ID may come from a stale account or a different ID
    // namespace. Accept only a current-session user ID independently confirmed
    // by /me using that session's bearer token, with a valid current email and
    // no contradictory email evidence. All other conflicts continue to fail
    // closed.
    if (bearerRelation === "bearer_matches_session_user"
        && sessionEmail && (!meEmail || meEmail === sessionEmail)) {
      return accept(sessionUserId, {
        identityVerification: "bearer_verified_session_user",
        idRelation,
        emailProof,
        bearerRelation,
      });
    }
    return {
      nativeIdentity: null,
      email: null,
      idShape: shape,
      reason,
      idRelation,
      emailProof,
      bearerRelation,
    };
  }

  getConversationKey() {
    try {
      const origin = location.origin;
      const pathname = location.pathname.replace(/\/+$/, "") || "/";
      const provisionalChat = (segment) => /^local-chatgpt(?::|%3a)/i.test(segment);
      if (pathname === "/") return origin;
      const normal = pathname.match(/^\/c\/([^/]+)$/);
      if (normal) return provisionalChat(normal[1]) ? null : `${origin}/c/${normal[1]}`;

      const projectConversation = pathname.match(/^\/g\/(g-p-[^/]+)\/c\/([^/]+)$/i);
      const projectHome = pathname.match(/^\/g\/(g-p-[^/]+)(?:\/project)?$/i);
      if (projectConversation && provisionalChat(projectConversation[2])) return null;
      const projectSegment = projectConversation?.[1] || projectHome?.[1] || null;
      if (!projectSegment) return null;
      // ChatGPT may decorate a Project resource id with a human-readable slug.
      // Bindings intentionally normalize that cosmetic suffix away.
      const m = projectSegment.match(/^(g-p-[0-9a-f]{32})(?:-[^/]*)?$/i);
      const projectId = m ? m[1] : projectSegment;
      const projectKey = `${origin}/g/${projectId}`;
      return projectConversation ? `${projectKey}/c/${projectConversation[2]}` : projectKey;
    } catch (_) {
      return null;
    }
  }

  getInputEl() {
    const legacy = document.querySelector('#prompt-textarea[contenteditable="true"]');
    if (legacy) return legacy;
    const candidates = document.querySelectorAll('div.ProseMirror[role="textbox"][contenteditable="true"]');
    return candidates.length === 1 && this.elementVisible(candidates[0])
      ? candidates[0]
      : null;
  }

  getSelectedComposerApps() {
    const input = this.getInputEl();
    if (!input) return [];
    const selected = new Set();
    for (const pill of input.querySelectorAll('[data-inline-selection-pill][data-symbol="ecosystemMention"][data-keyword]')) {
      const keyword = String(pill.getAttribute('data-keyword') || '').trim().toLowerCase();
      if (keyword) selected.add(keyword);
    }
    for (const keyword of this.getInlineAppMentionKeywords(input)) selected.add(keyword);
    return [...selected];
  }

  // Current ChatGPT composer (live 0.1.172 evidence): a selected App is an
  // inline span with data-appearance="inline-mention" carrying provider-owned
  // app-mention-name and app-mention-path attributes. Identity is the exact
  // app-mention-name; a path is required so plain text can never qualify.
  getInlineAppMentionNodes(root) {
    if (!root) return [];
    return [...root.querySelectorAll('span[data-appearance="inline-mention"][app-mention-name][app-mention-path]')]
      .filter((node) => String(node.getAttribute('app-mention-path') || '').trim() !== '');
  }

  getInlineAppMentionKeywords(root) {
    const out = new Set();
    for (const node of this.getInlineAppMentionNodes(root)) {
      const name = String(node.getAttribute('app-mention-name') || '').trim().toLowerCase();
      if (/^[a-z0-9_-]{1,64}$/.test(name)) out.add(name);
    }
    return [...out];
  }

  getLatestUserAppKeywords(latestUser = null) {
    const latest = latestUser || (() => {
      let turns = [...document.querySelectorAll('[data-message-author-role="user"]')];
      // ChatGPT (2026-10) renders user turns as div[data-user-message-bubble].
      if (!turns.length) turns = [...document.querySelectorAll('[data-user-message-bubble="true"]')];
      return turns[turns.length - 1] || null;
    })();
    if (!latest) return [];
    const selected = new Set();
    for (const pill of latest.querySelectorAll('[data-inline-selection-pill][data-symbol="ecosystemMention"][data-keyword]')) {
      const keyword = String(pill.getAttribute('data-keyword') || '').trim().toLowerCase();
      if (keyword) selected.add(keyword);
    }
    for (const keyword of this.getInlineAppMentionKeywords(latest)) selected.add(keyword);
    return [...selected];
  }

  getComposerTextWithoutAppPills() {
    const input = this.getInputEl();
    if (!input) return '';
    const clone = input.cloneNode(true);
    for (const node of clone.querySelectorAll('[data-inline-selection-pill][data-symbol="ecosystemMention"], [data-inline-selection-pill][data-keyword], [data-inline-selection-pill-cursor-target]')) {
      node.remove();
    }
    for (const node of this.getInlineAppMentionNodes(clone)) node.remove();
    for (const node of clone.querySelectorAll('a[href^="http://"], a[href^="https://"], [data-prompt-link-href^="http://"], [data-prompt-link-href^="https://"], [data-inline-selection-pill]')) {
      const href = String(
        node.getAttribute('data-prompt-link-href')
        || node.getAttribute('href')
        || node.getAttribute('data-url')
        || node.querySelector?.('a[href^="http://"], a[href^="https://"]')?.getAttribute?.('href')
        || '',
      ).trim();
      if (/^https?:\/\/\S+$/i.test(href)) {
        node.textContent = href;
      }
    }
    return String(clone.textContent || '').replace(/[\u200b-\u200d\u2060\uFEFF]/g, '').trim();
  }

  composerHasOnlyAppPills(requiredApps = []) {
    const requested = [...new Set(requiredApps.map((app) => String(app || '').trim().toLowerCase()).filter(Boolean))];
    const selected = this.getSelectedComposerApps();
    if (!requested.length || requested.some((app) => !selected.includes(app))) return false;
    return this.getComposerTextWithoutAppPills() === '';
  }

  // The composer's own native mention popup, resolved through the provider's
  // own association attributes (aria-controls / aria-owns) or, on newer
  // ChatGPT builds, the provider's own mention shell class. There is
  // deliberately no document-wide menu/button fallback: when neither the
  // composer nor a strictly validated provider shell owns a visible popup, App
  // selection fails closed instead of clicking an unrelated control that
  // happens to share the keyword.
  getComposerOwnedPopup(input = this.getInputEl()) {
    if (!input) return null;
    const visible = (element) => Boolean(element && (element.offsetWidth || element.offsetHeight || element.getClientRects?.().length));
    for (const attribute of ['aria-controls', 'aria-owns']) {
      const id = String(input.getAttribute(attribute) || '').trim();
      if (!id) continue;
      const popup = document.getElementById(id);
      if (popup && !input.contains(popup) && visible(popup)) return popup;
    }
    return this.getProviderMentionShell(input, visible);
  }

  // Live 2026-10-25 evidence: the current ChatGPT @ picker is a single
  // provider-owned `ComposerTopMenuShell-*` overlay with no aria-controls or
  // aria-owns link on the input, and no menu/listbox/option roles. It is
  // accepted as this composer's popup only while this composer is the focused
  // editor in a focused document and its plain input text is still exactly the
  // mention search (`@` or `@keyword`), and only when exactly one such visible
  // shell exists. Anything else returns nothing.
  getProviderMentionShell(input, visible) {
    if (input !== document.activeElement && !input.contains(document.activeElement)) return null;
    if (typeof document.hasFocus === 'function' && !document.hasFocus()) return null;
    if (!/^@[a-z0-9_-]{0,64}$/.test(String(this.getComposerTextWithoutAppPills() || '').toLowerCase())) return null;
    const isMentionShell = (element) => String(element.getAttribute('class') || '').split(/\s+/)
      .some((token) => /^ComposerTopMenuShell-.+$/.test(token));
    const shells = [...document.querySelectorAll('div[class*="ComposerTopMenuShell-"]')]
      .filter((element) => isMentionShell(element) && visible(element) && !input.contains(element));
    return shells.length === 1 ? shells[0] : null;
  }

  // Live 0.1.168 evidence: after trusted `@herdr` keys ChatGPT renders the
  // mention suggestion rows inside the composer-owned popup (no menu/listbox
  // role). Return visible buttons in that popup whose text is exactly the
  // keyword; callers must subtract the pre-typing baseline so only buttons
  // that appeared because of this search are candidates. No owned popup means
  // no candidates.
  getComposerAppSuggestionButtons(keyword) {
    const wanted = String(keyword || '').trim().toLowerCase();
    const input = this.getInputEl();
    if (!wanted || !input) return [];
    const popup = this.getComposerOwnedPopup(input);
    if (!popup) return [];
    const visible = (element) => Boolean(element && (element.offsetWidth || element.offsetHeight || element.getClientRects?.().length));
    const out = new Set();
    for (const button of popup.querySelectorAll('button, [role="button"]')) {
      if (!visible(button) || input.contains(button) || button.disabled) continue;
      const exactLabel = [button, ...button.querySelectorAll('span, div')].some((node) => (
        String(node.textContent || '').replace(/\s+/g, ' ').trim().toLowerCase() === wanted
      ));
      if (!exactLabel) continue;
      out.add(button);
    }
    return [...out];
  }

  getComposerAppCandidates(keyword) {
    const wanted = String(keyword || '').trim().toLowerCase();
    const input = this.getInputEl();
    if (!wanted || !input) return [];
    const visible = (element) => Boolean(element && (element.offsetWidth || element.offsetHeight || element.getClientRects?.().length));
    // Only the popup the composer itself owns is searched. A document-wide
    // popover/menu/listbox scan can pick a sidebar or unrelated control with
    // the same keyword, so it is never used as a fallback.
    const popup = this.getComposerOwnedPopup(input);
    if (!popup) return [];
    const keywordMatches = (element) => {
      const nodes = [
        element,
        ...Array.from(element.querySelectorAll?.('[data-keyword], [data-value]') || []),
      ];
      return nodes.some((candidate) => [
        candidate?.getAttribute?.('data-keyword'),
        candidate?.getAttribute?.('data-value'),
      ].some((value) => String(value || '').trim().toLowerCase() === wanted));
    };
    const seen = new Set();
    const matches = [];
    const selectors = [
      '[role="option"]',
      '[role="menuitem"]',
      '[data-testid*="app"]',
      '[tabindex="0"]',
    ];
    for (const node of popup.querySelectorAll(selectors.join(','))) {
      if (!visible(node) || input.contains(node) || seen.has(node)) continue;
      // Exact provider keyword identity only. A text substring match is never
      // enough to activate an App.
      if (!keywordMatches(node)) continue;
      seen.add(node);
      matches.push(node);
    }
    return matches.sort((a, b) => {
      const score = (node) => {
        const role = node.getAttribute('role') || '';
        const testid = node.getAttribute('data-testid') || '';
        let value = 0;
        if (keywordMatches(node)) value += 100;
        if (role === 'option') value += 50;
        if (role === 'menuitem') value += 40;
        if (/app|connector|mention/i.test(testid)) value += 20;
        return value;
      };
      return score(b) - score(a);
    });
  }

  // Accepted user bubbles (2026-10) render the same App chip without the
  // app-mention-* attributes, only as a provider-owned prompt link
  // (`data-prompt-link-href="app://<id>"` plus `data-prompt-link-label="$<name>"`,
  // #754). The app:// href is provider-owned, so plain text still never
  // qualifies as a requested App, and the href itself is the mention path.
  getAcceptedPromptLinkAppMentions(root) {
    if (!root || typeof root.querySelectorAll !== 'function') return [];
    const out = [];
    for (const node of root.querySelectorAll(
      '[data-appearance="inline-mention"][data-prompt-link-href][data-prompt-link-label]',
    )) {
      const href = String(node.getAttribute('data-prompt-link-href') || '').trim();
      if (!/^app:\/\/\S/.test(href)) continue;
      const name = String(node.getAttribute('data-prompt-link-label') || '')
        .trim().replace(/^[$@]+/, '').trim().toLowerCase();
      if (!/^[a-z0-9_-]{1,64}$/.test(name)) continue;
      out.push({ name, path: href.slice(0, 240) });
    }
    return out;
  }

  // App identity carried by one exact accepted provider user message. Only the
  // provider's own inline mention nodes with a non-empty app-mention-path count:
  // plain text (including a typed `@herdr`) never selected an App, and a
  // composer pill that never landed in the turn is not delivery proof. Any
  // ambiguity (zero or several carriers of the same id) fails closed.
  getAcceptedUserAppIdentity(messageId) {
    const id = String(messageId || '').trim();
    if (!id) return [];
    const carriers = [...document.querySelectorAll('[data-message-id]')]
      .filter((node) => String(node.getAttribute('data-message-id') || '') === id);
    if (carriers.length !== 1) return [];
    const carrier = carriers[0];
    const turn = (carrier.matches?.('[data-message-author-role="user"]') ? carrier : null)
      || carrier.querySelector?.('[data-message-author-role="user"]')
      || carrier.closest?.('[data-message-author-role="user"]')
      || (carrier.matches?.('[data-user-message-bubble="true"]') ? carrier : null)
      || carrier.querySelector?.('[data-user-message-bubble="true"]')
      || carrier.closest?.('[data-user-message-bubble="true"]')
      || carrier;
    const seen = new Set();
    const out = [];
    const add = (name, path) => {
      const trimmed = String(path || '').trim();
      if (!/^[a-z0-9_-]{1,64}$/.test(name) || !trimmed || seen.has(name)) return;
      seen.add(name);
      out.push({ name, path: trimmed.slice(0, 240) });
    };
    for (const mention of this.getInlineAppMentionNodes(turn)) {
      add(
        String(mention.getAttribute('app-mention-name') || '').trim().toLowerCase(),
        mention.getAttribute('app-mention-path'),
      );
    }
    for (const mention of this.getAcceptedPromptLinkAppMentions(turn)) add(mention.name, mention.path);
    return out;
  }


  // Fixed-shape, non-sensitive App search diagnostics. Returns only booleans
  // and small counts derived from DOM structure; never page or draft text.
  // Used to discriminate "native suggestions never opened" from "opened in a
  // root this adapter does not scan" without loosening the identity contract.
  describeComposerAppSearch(keyword) {
    const wanted = String(keyword || '').trim().toLowerCase();
    const input = this.getInputEl();
    const visible = (element) => Boolean(element && (element.offsetWidth || element.offsetHeight || element.getClientRects?.().length));
    const count = (selector) => [...document.querySelectorAll(selector)]
      .filter((node) => visible(node) && !(input && input.contains(node))).length;
    const clamp = (n) => Math.min(Number(n) || 0, 50);
    const plain = input ? this.getComposerTextWithoutAppPills().toLowerCase() : '';
    const controlsId = input?.getAttribute?.('aria-controls') || input?.getAttribute?.('aria-owns') || '';
    const controlsTarget = controlsId ? document.getElementById(controlsId) : null;
    return {
      composer_found: Boolean(input),
      document_has_focus: typeof document.hasFocus === 'function' ? document.hasFocus() : false,
      document_visible: document.visibilityState === 'visible',
      composer_focused: Boolean(input && (input === document.activeElement || input.contains(document.activeElement))),
      composer_is_prompt_textarea: input?.id === 'prompt-textarea',
      search_text_committed: Boolean(wanted) && plain === `@${wanted}`,
      selected_pill_count: clamp(input ? input.querySelectorAll('[data-inline-selection-pill]').length : 0),
      inline_mention_count: clamp(input ? this.getInlineAppMentionNodes(input).length : 0),
      inline_mention_names: input ? this.getInlineAppMentionKeywords(input).slice(0, 5) : [],
      inline_mention_paths: input ? this.getInlineAppMentionNodes(input).slice(0, 3).map((n) => String(n.getAttribute('app-mention-path') || '').toLowerCase().replace(/[^a-z0-9_.:\/-]/g, '').slice(0, 80)) : [],
      composer_aria_expanded: input?.getAttribute?.('aria-expanded') === 'true',
      composer_aria_controls_present: Boolean(controlsId),
      composer_aria_controls_visible: visible(controlsTarget),
      composer_owned_popup_visible: Boolean(this.getComposerOwnedPopup(input)),
      visible_popover_roots: clamp(count('.popover')),
      visible_menu_roots: clamp(count('[role="menu"]')),
      visible_listbox_roots: clamp(count('[role="listbox"]')),
      visible_dialog_roots: clamp(count('[role="dialog"]')),
      visible_popper_wrappers: clamp(count('[data-radix-popper-content-wrapper]')),
      visible_option_nodes: clamp(count('[role="option"]')),
      visible_keyword_nodes: clamp([...document.querySelectorAll('[data-keyword]')]
        .filter((node) => visible(node) && !(input && input.contains(node))
          && String(node.getAttribute('data-keyword') || '').trim().toLowerCase() === wanted).length),
      candidate_count: clamp(input && wanted ? this.getComposerAppCandidates(wanted).length : 0),
      ...(() => {
        // Structure-only search for an unroled suggestion list: count visible
        // leaf-ish elements outside the composer whose own text is exactly the
        // keyword, and describe the first one's ancestors by tag/role/testid.
        if (!wanted) return {};
        const exact = [...document.querySelectorAll('body *')].filter((node) => {
          if (!visible(node) || (input && input.contains(node)) || node.children.length > 3) return false;
          return String(node.textContent || '').trim().toLowerCase() === wanted;
        });
        const chain = [];
        let cur = exact[0] || null;
        for (let i = 0; cur && i < 8; i += 1, cur = cur.parentElement) {
          const testid = String(cur.getAttribute('data-testid') || '').replace(/[^a-z0-9_-]/gi, '').slice(0, 40);
          chain.push([cur.tagName.toLowerCase(), cur.getAttribute('role') || '', testid,
            cur.hasAttribute('data-radix-popper-content-wrapper') ? 'popper' : '',
            /fixed|absolute/.test(getComputedStyle(cur).position) ? getComputedStyle(cur).position : ''].join('|'));
        }
        // Structure of an exact-keyword node inside the composer form but
        // outside the editor (a possible attachment chip): attribute names,
        // up to three class tokens, and whether aria-label equals the keyword.
        const form = input?.closest?.('form');
        const inForm = form ? exact.find((node) => form.contains(node)) : null;
        const formChain = [];
        let fc = inForm || null;
        for (let i = 0; fc && fc !== form && i < 7; i += 1, fc = fc.parentElement) {
          const names = [...fc.attributes].map((a) => a.name).filter((n) => /^[a-z-]{1,40}$/.test(n)).slice(0, 12);
          const classes = String(fc.getAttribute('class') || '').split(/\s+/).filter((c) => /^[A-Za-z0-9_:\[\]./%-]{1,40}$/.test(c)).slice(0, 3);
          formChain.push(`${fc.tagName.toLowerCase()}|${names.join(',')}|${classes.join(' ')}|${String(fc.getAttribute('aria-label') || '').trim().toLowerCase() === wanted ? 'label=kw' : ''}`);
        }
        // Editor-internal structure: tag, attribute names, and sanitized
        // values of identity-like data attributes only (no text content).
        const editorNodes = input ? [...input.querySelectorAll('*')].slice(0, 16).map((node) => {
          const names = [...node.attributes].map((a) => a.name).filter((n) => /^[a-z-]{1,40}$/.test(n)).slice(0, 10);
          const ids = [...node.attributes]
            .filter((a) => /^data-(keyword|symbol|type|id|mention|app|kind|node-type|entity)/.test(a.name))
            .map((a) => `${a.name}=${String(a.value || '').toLowerCase().replace(/[^a-z0-9_.:-]/g, '').slice(0, 40)}`)
            .slice(0, 6);
          return `${node.tagName.toLowerCase()}|${names.join(',')}|${ids.join(';')}|${String(node.textContent || '').trim().toLowerCase() === wanted ? 'kw' : ''}`;
        }) : [];
        return {
          editor_nodes: editorNodes,
          editor_contains_exact_keyword: Boolean(input && String(input.textContent || '').replace(/\uFEFF/g, '').trim().toLowerCase() === wanted),
          exact_keyword_form_chain: formChain,
          visible_exact_keyword_text_nodes: clamp(exact.length),
          exact_keyword_ancestor_chain: chain,
          exact_keyword_in_composer_form: Boolean(exact[0] && input?.closest?.('form')?.contains(exact[0])),
        };
      })(),
    };
  }

  getWatchMainWorldSelector() {
    const input = this.getInputEl();
    if (!input) return null;
    return input.id === 'prompt-textarea'
      ? '#prompt-textarea[contenteditable="true"]'
      : 'div.ProseMirror[role="textbox"][contenteditable="true"]';
  }

  // Page-level generation authority. The composer-scoped candidate list can miss
  // the stop control during thinking/tool phases, while the page-wide control is
  // still present. Any visible, strictly validated stop control on the
  // conversation page means a generation is running; the same page-wide scan is
  // already used by the MAIN-world render-containment script.
  isGenerationInProgress() {
    const stopLabel = /^(?:stop|stop generating|stop streaming|stop response|停止|停止生成|停止流式|停止回答)$/i;
    const selectors = [
      'button[data-testid*="stop"]',
      '[role="button"][data-testid*="stop"]',
      'button[aria-label*="stop" i]',
      '[role="button"][aria-label*="stop" i]',
      'button[aria-label*="停止"]',
      '[role="button"][aria-label*="停止"]',
    ];
    for (const selector of selectors) {
      for (const el of document.querySelectorAll(selector)) {
        if (!this.elementVisible(el)) continue;
        const testId = String(el.getAttribute('data-testid') || '').trim().toLowerCase();
        if (testId.includes('stop')) return true;
        const values = [el.getAttribute('aria-label'), el.getAttribute('title'), el.innerText, el.textContent]
          .map((value) => String(value || '').trim().replace(/\s+/g, ' '))
          .filter(Boolean);
        if (values.some((value) => stopLabel.test(value))) return true;
      }
    }
    return false;
  }

  getSendButtonCandidates() {
    const selectors = [
      'button[data-testid="send-button"]',
      'button[data-testid="composer-send-button"]',
      'button[aria-label="发送提示"]',
      'button[aria-label="Send prompt"]',
      'button[aria-label*="发送提示"]',
      'button[aria-label*="Send prompt" i]',
      'button[aria-label*="发送"]',
      'button[aria-label*="Send" i]',
    ];
    const seen = new Set();
    const out = [];
    for (const sel of selectors) {
      for (const el of document.querySelectorAll(sel)) {
        if (!seen.has(el)) { seen.add(el); out.push(el); }
      }
    }
    return out;
  }

  getSendButton() {
    return this.getSendButtonCandidates()[0] || null;
  }

  getStopButtonCandidates() {
    const input = this.getInputEl();
    const scope = input?.closest?.("form") || input?.parentElement?.parentElement || document;
    const selectors = [
      'button[data-testid="stop-button"]',
      '[role="button"][data-testid="stop-button"]',
      'button[aria-label="Stop generating" i]',
      'button[aria-label="Stop streaming" i]',
      'button[aria-label="停止生成"]',
      'button[aria-label="停止流式"]',
      'button[aria-label="停止"]',
    ];
    const seen = new Set();
    const out = [];
    for (const selector of selectors) {
      for (const el of scope.querySelectorAll?.(selector) || []) {
        if (!seen.has(el)) { seen.add(el); out.push(el); }
      }
    }
    return out;
  }

  getComposerActionAnchor() {
    const input = this.getInputEl();
    const scope = input?.closest?.("form") || input?.parentElement?.parentElement || document;
    const selectors = [
      'button[data-testid="send-button"]',
      'button[data-testid="composer-send-button"]',
      'button[data-testid="stop-button"]',
      'button[aria-label*="Stop" i]',
      'button[aria-label*="停止"]',
      'button.composer-submit-button-color',
    ];
    for (const selector of selectors) {
      const button = scope.querySelector?.(selector);
      if (button) return button.closest?.("div.inline-flex") || button;
    }
    const button = this.getSendButton();
    return button?.closest?.("div.inline-flex") || button;
  }
}

registerH2WAdapter(new ChatGPTAdapter());
