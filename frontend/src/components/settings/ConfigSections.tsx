import * as stylex from '@stylexjs/stylex';
import {Link} from '@tanstack/react-router';
import {useState} from 'react';
import {useLazyLoadQuery} from 'react-relay';

import type {ToolsQuery as TToolsQuery} from '../../__generated__/ToolsQuery.graphql';
import {useToast} from '../../lib/toast';
import {commitDeleteSetting} from '../../relay/DeleteSettingMutation';
import {commitSetSetting} from '../../relay/SetSettingMutation';
import {toolsQuery} from '../../relay/ToolsQuery';
import {colors, type} from '../../theme/tokens.stylex';
import {useQueryRetry} from '../QueryBoundary';
import {badge} from '../ui';
import {McpTab} from './McpTab';
import {NotificationsTab} from './NotificationsTab';
import {
  ConfigKeyRow,
  EmptyLine,
  SettingRow,
  SettingsGroupBlock,
  useConfigSettings,
} from './SettingRow';
import {ToolsTab} from './ToolsTab';

/* The sections built from `config_settings` keys that used to sit, raw, on
   the Config tab. Each key is edited next to the feature it controls; the
   row copy here is shorter than the server's description, which Advanced
   still shows in full. */

export function ToolsSection() {
  return (
    <>
      <McpTab />
      <ToolsTab />
    </>
  );
}

/* ── Approvals ───────────────────────────────────────────────────────── */

// `ACTIONS` in edge/src/gql/approval.rs: the agent's destructive writes that
// `approval.required_actions` can hold for a human.
const GATED_ACTIONS = [
  {name: 'delete_workflow', label: 'Delete a workflow'},
  {name: 'delete_automation', label: 'Delete an automation'},
  {name: 'delete_skill', label: 'Delete a skill'},
  {name: 'call_mcp_tool', label: 'Call an MCP tool'},
] as const;

/** `required_actions`: '' and 'none' gate nothing, 'all' gates every action. */
function parseRequired(raw: string): Set<string> {
  const names = raw
    .split(',')
    .map((n) => n.trim())
    .filter(Boolean);
  if (names.length > 0 && names.every((n) => n === 'all'))
    return new Set(GATED_ACTIONS.map((a) => a.name));
  return new Set(names.filter((n) => n !== 'none'));
}

export function ApprovalsSection() {
  const config = useConfigSettings();
  const tools = useLazyLoadQuery<TToolsQuery>(
    toolsQuery,
    {},
    {fetchPolicy: 'store-and-network', fetchKey: useQueryRetry()},
  ).tools;
  const asked = tools.filter((t) => t.enabled && t.requiresApproval);

  return (
    <>
      <SettingsGroupBlock title="Agent actions" hint="Held as a request on the Activity page">
        <RequiredActionsRow raw={config.get('approval.required_actions')?.value ?? ''} />
      </SettingsGroupBlock>

      <SettingsGroupBlock
        title="Tools that ask first"
        hint={
          <>
            Set per tool on <Link to="/settings/tools">Tools and MCP</Link>
          </>
        }
      >
        {asked.length === 0 ? (
          <EmptyLine>None. Every enabled tool runs without asking.</EmptyLine>
        ) : (
          <div {...stylex.props(s.chips)}>
            {asked.map((t) => (
              <span key={t.key} {...stylex.props(badge.base, s.chip)}>
                {t.name}
              </span>
            ))}
          </div>
        )}
      </SettingsGroupBlock>
    </>
  );
}

function RequiredActionsRow({raw}: {raw: string}) {
  const toast = useToast();
  const [busy, setBusy] = useState(false);
  const on = parseRequired(raw);

  async function toggle(name: string, checked: boolean) {
    const next = new Set(on);
    if (checked) next.add(name);
    else next.delete(name);
    // Written as the names it holds — 'all' would also gate any action added
    // later, which a box ticked today should not silently opt into.
    const value = GATED_ACTIONS.filter((a) => next.has(a.name))
      .map((a) => a.name)
      .join(',');
    setBusy(true);
    try {
      if (value)
        await commitSetSetting({key: 'approval.required_actions', value, allowManaged: false});
      else await commitDeleteSetting({key: 'approval.required_actions', allowManaged: false});
    } catch (e) {
      toast.push((e as Error).message || String(e), 'error');
    } finally {
      setBusy(false);
    }
  }

  return (
    <SettingRow
      wide
      label="Ask before the agent…"
      description="A ticked action isn't performed when the agent asks for it; it waits for you to approve it. Your own clicks are never held."
    >
      <div {...stylex.props(s.checks)}>
        {GATED_ACTIONS.map((a) => (
          <label key={a.name} {...stylex.props(s.check)}>
            <input
              type="checkbox"
              checked={on.has(a.name)}
              disabled={busy}
              onChange={(e) => void toggle(a.name, e.target.checked)}
            />
            {a.label}
          </label>
        ))}
      </div>
    </SettingRow>
  );
}

/* ── Browser ─────────────────────────────────────────────────────────── */

export function BrowserSection() {
  const config = useConfigSettings();
  return (
    <SettingsGroupBlock title="Chromium">
      <ConfigKeyRow
        setting={config.get('browser.cdp_url')}
        label="DevTools endpoint"
        description="Where browser reads attach. If nothing is listening, a browser is launched here on demand; point it at another machine to use a browser there."
        mono
      />
      <ConfigKeyRow
        setting={config.get('browser.executable')}
        label="Executable"
        description="Chrome, Brave, Edge, Chromium or Vivaldi. Unset, the usual install locations are tried. Only used when launching."
        mono
      />
      <ConfigKeyRow
        setting={config.get('browser.profile_dir')}
        label="Profile directory"
        description="A dedicated profile, so sign-ins persist between runs. Never point it at your everyday profile."
        mono
      />
    </SettingsGroupBlock>
  );
}

/* ── Bots and notifications ──────────────────────────────────────────── */

export function BotsSection() {
  const config = useConfigSettings();
  return (
    <>
      <SettingsGroupBlock title="Who may use the bots" hint="Comma-separated user IDs">
        <ConfigKeyRow
          setting={config.get('telegram.allowed_users')}
          label="Telegram"
          description="Empty rejects everyone. Get your ID from @userinfobot."
          mono
        />
        <ConfigKeyRow
          setting={config.get('discord.allowed_users')}
          label="Discord"
          description="Empty rejects everyone. Turn on Developer Mode, then right-click a user and Copy User ID."
          mono
        />
      </SettingsGroupBlock>
      <NotificationsTab />
    </>
  );
}

/* ── General ─────────────────────────────────────────────────────────── */

// `Intl.supportedValuesOf` postdates the TS lib this project targets.
const supportedValuesOf = (Intl as {supportedValuesOf?: (key: string) => string[]})
  .supportedValuesOf;
const ZONES: readonly string[] = supportedValuesOf?.call(Intl, 'timeZone') ?? [];

export function GeneralSection() {
  const config = useConfigSettings();
  const local = Intl.DateTimeFormat().resolvedOptions().timeZone;
  return (
    <SettingsGroupBlock title="Scheduling">
      <ConfigKeyRow
        setting={config.get('scheduler.timezone')}
        label="Timezone"
        description={`The zone automation schedules run in. Unset, JARVIS_TIMEZONE, then the server's own zone. This browser is in ${local}.`}
        listId="settings-timezones"
      />
      <datalist id="settings-timezones">
        {ZONES.map((z) => (
          <option key={z} value={z} />
        ))}
      </datalist>
    </SettingsGroupBlock>
  );
}

const s = stylex.create({
  checks: {display: 'flex', flexDirection: 'column', gap: 6},
  check: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    fontSize: type.tUi,
    color: colors.text,
    cursor: 'pointer',
    userSelect: 'none',
  },
  chips: {
    display: 'flex',
    flexWrap: 'wrap',
    gap: 6,
    paddingBlock: 12,
    borderBlockStartWidth: 1,
    borderBlockStartStyle: 'solid',
    borderBlockStartColor: colors.border,
  },
  chip: {fontFamily: type.mono},
});
