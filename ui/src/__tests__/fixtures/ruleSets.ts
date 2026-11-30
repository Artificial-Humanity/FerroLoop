import { vi } from "vitest";
import { HubApiClient } from "../../api/client";
import { parseRuleSetsResponse } from "../../api/ruleSets";
import type { RuleSetsResponse } from "../../types/api";

// Copied byte for byte from `golden_json_of_the_rule_sets` in
// crates/hub/src/permissions_api_tests.rs. If the Hub's JSON changes, both tests must change.
export const GOLDEN_RULE_SETS =
  '{"capabilities":[{"default":"ask","id":"fs_read_workspace"},' +
  '{"default":"ask","id":"fs_read_external"},' +
  '{"default":"ask","id":"fs_write_workspace"},' +
  '{"default":"ask","id":"fs_write_external"},' +
  '{"default":"deny","id":"fs_write_protected"},' +
  '{"default":"ask","id":"shell_exec"},' +
  '{"default":"ask","id":"network_web"},' +
  '{"default":"ask","id":"mcp_tool_call"}],' +
  '"rule_sets":[' +
  '{"effects":{"fs_read_external":"ask","fs_read_workspace":"allow",' +
  '"fs_write_external":"ask","fs_write_protected":"deny","fs_write_workspace":"deny",' +
  '"mcp_tool_call":"ask","network_web":"deny","shell_exec":"ask"},' +
  '"id":"read-only","pattern_rules":[]},' +
  '{"effects":{"fs_read_external":"ask","fs_read_workspace":"allow",' +
  '"fs_write_external":"ask","fs_write_protected":"deny","fs_write_workspace":"allow",' +
  '"mcp_tool_call":"ask","network_web":"deny","shell_exec":"ask"},' +
  '"id":"workspace","pattern_rules":[]},' +
  '{"effects":{"fs_read_external":"ask","fs_read_workspace":"allow",' +
  '"fs_write_external":"ask","fs_write_protected":"deny","fs_write_workspace":"allow",' +
  '"mcp_tool_call":"ask","network_web":"allow","shell_exec":"ask"},' +
  '"id":"workspace-web","pattern_rules":[]},' +
  '{"effects":{"fs_read_external":"ask","fs_read_workspace":"ask",' +
  '"fs_write_external":"ask","fs_write_protected":"deny","fs_write_workspace":"ask",' +
  '"mcp_tool_call":"ask","network_web":"ask","shell_exec":"ask"},' +
  '"id":"custom","pattern_rules":[]}]}';

/** The golden rule sets as `HubApiClient.getRuleSets` returns them. */
export function goldenRuleSets(): RuleSetsResponse {
  return parseRuleSetsResponse(JSON.parse(GOLDEN_RULE_SETS));
}

/** Make every `HubApiClient` answer `getRuleSets` with the golden rule sets. */
export function stubGoldenRuleSets() {
  return vi.spyOn(HubApiClient.prototype, "getRuleSets").mockResolvedValue(goldenRuleSets());
}
