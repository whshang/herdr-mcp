import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const plannerSkillSource = readFileSync(new URL("../assets/herdr-mcp-SKILL.md", import.meta.url), "utf8");

test("user loads the bundled planner skill | Given the release-matched skill asset | When it is served for eager loading | Then it stays within the size budget", () => {
  assert.match(plannerSkillSource, /# Herdr-MCP remote planner/);
  assert.ok(plannerSkillSource.split("\n").length <= 150, "main Skill should stay thin enough for eager loading");
  assert.ok(Buffer.byteLength(plannerSkillSource, "utf8") < 12000, "main Skill should stay below 12 KiB");
});

test("agent-dispatch skill keeps host policy external to worker selection", () => {
  const content = readFileSync(
    new URL("../assets/herdr/skills/agent-dispatch/SKILL.md", import.meta.url),
    "utf8",
  );
  assert.match(content, /External host outcome/);
  assert.match(content, /no Herdr execution identity or result fields/);
  assert.match(content, /Host policy is external to Agent Dispatch/);
  assert.match(content, /stable `idempotency_key`/);
  assert.match(content, /delivery evidence says `not_delivered`/);
  assert.doesNotMatch(content, /one bounded, identical retry/);
  assert.doesNotMatch(content, /existing compatible local Agent/);
  assert.doesNotMatch(content, /fallback chain stops/);
});

test("user gets a bounded supervisor tier | Given the served planner policy | When delegation and completion-wake rules are read | Then one designated supervisor may re-dispatch, workers never re-dispatch, and the planner reads one compact inbox per wake", () => {
  const globalAgents = readFileSync(new URL("../assets/herdr/AGENTS.md", import.meta.url), "utf8");
  const dispatchSkill = readFileSync(
    new URL("../assets/herdr/skills/agent-dispatch/SKILL.md", import.meta.url),
    "utf8",
  );
  const orchestration = readFileSync(
    new URL("../assets/herdr/skills/development-orchestration/SKILL.md", import.meta.url),
    "utf8",
  );

  assert.match(globalAgents, /designate one local supervisor per task/);
  assert.match(globalAgents, /Workers never re-dispatch/);
  assert.match(globalAgents, /one compact `agent\.task\.inbox`/);
  assert.match(globalAgents, /`final_excerpt` before `agent\.read`/);
  assert.match(globalAgents, /ack in one `task_ids` batch/);
  assert.match(globalAgents, /bounded `wait_ms` \(max 60000\)/);
  assert.match(globalAgents, /"continue" resumes/);
  assert.match(dispatchSkill, /single designated dispatcher/);
  assert.match(dispatchSkill, /that task's single supervisor/);
  assert.doesNotMatch(dispatchSkill, /and middle-manager delegation\./);
  assert.match(orchestration, /Delegation depth is two: planner -> supervisor -> workers/);
  assert.match(orchestration, /appoint one local supervisor per task/);
  assert.match(orchestration, /final review of what comes back/);
  assert.match(orchestration, /only a task's designated supervisor dispatches/);
});

test("user gets explicit connected-tool shapes | Given progressive Herdr Skills | When domain contracts are read | Then device, params, execution, confirmation, and idempotency rules are explicit", () => {
  const workstation = readFileSync(
    new URL("../assets/herdr/skills/workstation-control/SKILL.md", import.meta.url),
    "utf8",
  );
  const execution = readFileSync(
    new URL("../assets/herdr/skills/execution/SKILL.md", import.meta.url),
    "utf8",
  );
  const mutation = readFileSync(
    new URL("../assets/herdr/skills/files-mutation/SKILL.md", import.meta.url),
    "utf8",
  );
  const orchestration = readFileSync(
    new URL("../assets/herdr/skills/development-orchestration/SKILL.md", import.meta.url),
    "utf8",
  );
  const paneLocal = readFileSync(new URL("../assets/herdr-agent-SKILL.md", import.meta.url), "utf8");

  assert.match(workstation, /Put `device` inside the public tool arguments object/);
  assert.match(workstation, /`params` as a JSON object \(preferred\) or a \*\*JSON object string\*\*/);
  assert.doesNotMatch(workstation, /herdr_call\([^\n]+params=\{/);
  assert.match(workstation, /Bare workspace\/pane ids are scoped/);
  assert.match(execution, /`command` \*\*or\*\* `steps`, never both/);
  assert.match(execution, /include the exact `project_root`/);
  assert.match(mutation, /Read the target\/diff before setting `confirm_dirty` or `confirm_busy`/);
  assert.match(mutation, /Never use `herdr_fs_write` as a shortcut/);
  assert.match(orchestration, /Herdr-MCP development-only retrospective/);
  assert.match(paneLocal, /pane-local only.*remote\/Web planner.*progressive Skills/s);
});

test("user gets conversation-bound WebChat dispatch guidance | Given the served planner policy | When a WebChat caller dispatches | Then it uses herdr_call with current_user_message, knows herdr_prompt never binds, and reports parent_session reason", () => {
  const globalAgents = readFileSync(new URL("../assets/herdr/AGENTS.md", import.meta.url), "utf8");
  const dispatchSkill = readFileSync(
    new URL("../assets/herdr/skills/agent-dispatch/SKILL.md", import.meta.url),
    "utf8",
  );
  for (const doc of [globalAgents, dispatchSkill, plannerSkillSource]) {
    assert.match(doc, /`herdr_call`[^\n]*`method: "herdr_mcp\.agent\.task\.dispatch"`/);
    assert.match(doc, /verbatim current user turn|current user turn, verbatim/);
    assert.match(doc, /`current_user_message`/);
    assert.match(doc, /`herdr_prompt`[^\n]*never (performs source-turn binding|binds|does)/);
    assert.match(doc, /reason/);
    assert.match(doc, /device whose browser hosts this chat/);
    assert.match(doc, /unsure which (device|one)[^\n]*(say so|guessing)/);
    // #774: the hosting device is discoverable, and a cross-device dispatch has
    // its own actionable reason instead of a misleading digest miss.
    assert.match(doc, /hosts_caller_browser/);
    assert.match(doc, /`herdr_devices`/);
    assert.match(doc, /caller_browser_on_other_device/);
    // #774 review: the redispatch rule must be qualified, never "always
    // redispatch" and never a blanket "report instead of redispatching".
    // Exactly one redispatch, only for the other-device reason, only to the
    // device flagged hosts_caller_browser; every other reason is reported.
    assert.match(
      doc,
      /redispatch (exactly )?once[^.]{0,120}`hosts_caller_browser`/i,
      "the only permitted redispatch is a single one to the device flagged hosts_caller_browser",
    );
    assert.match(
      doc,
      /for every other `bound:false` reason[\s\S]{0,200}do not (re)?dispatch|do not (re)?dispatch[\s\S]{0,200}for every other `bound:false` reason/i,
      "every other bound:false reason must be reported without redispatching",
    );
  }
  // The two documents that describe the redispatch in full must also say the
  // flag has to exist before it is used: the planner may never invent a device.
  for (const doc of [globalAgents, dispatchSkill]) {
    assert.match(doc, /that flag exists|actually flags such a device/);
  }
});
