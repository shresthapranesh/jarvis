import * as stylex from '@stylexjs/stylex';
import {useEffect, useState} from 'react';
import type {ReactNode} from 'react';
import {useLazyLoadQuery} from 'react-relay';

import type {SettingsQuery as TSettingsQuery} from '../../__generated__/SettingsQuery.graphql';
import {useToast} from '../../lib/toast';
import {commitDeleteSetting} from '../../relay/DeleteSettingMutation';
import {commitSetSetting} from '../../relay/SetSettingMutation';
import {settingsQuery} from '../../relay/SettingsQuery';
import {colors, type} from '../../theme/tokens.stylex';
import {useQueryRetry} from '../QueryBoundary';
import {badge, btn, field} from '../ui';
import {settingsBadge} from './settings.styles';

export type Setting = TSettingsQuery['response']['settings'][number];

/** Every config key, by key — the stored ones plus the known unset ones. */
export function useConfigSettings(): Map<string, Setting> {
  const data = useLazyLoadQuery<TSettingsQuery>(
    settingsQuery,
    {},
    {fetchPolicy: 'store-and-network', fetchKey: useQueryRetry()},
  );
  return new Map(data.settings.map((s) => [s.key, s]));
}

/* ── Layout ──────────────────────────────────────────────────────────── */

/** A titled run of rows inside a section. */
export function SettingsGroupBlock({
  title,
  hint,
  actions,
  children,
}: {
  title: string;
  hint?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section {...stylex.props(s.group)}>
      <GroupHeading title={title} hint={hint} actions={actions} />
      <div {...stylex.props(s.rows)}>{children}</div>
    </section>
  );
}

/** A group's heading on its own, for groups whose body is a list or grid
 *  rather than rows (the model catalog, MCP servers, channels). */
export function GroupHeading({
  title,
  hint,
  actions,
}: {
  title: string;
  hint?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <div {...stylex.props(s.groupHead)}>
      <h2 {...stylex.props(s.groupTitle)}>{title}</h2>
      {hint && <span {...stylex.props(s.groupHint)}>{hint}</span>}
      {actions && <span {...stylex.props(s.groupActions)}>{actions}</span>}
    </div>
  );
}

/** "Nothing here yet" as one quiet line, not a padded box. */
export function EmptyLine({children}: {children: ReactNode}) {
  return <p {...stylex.props(s.emptyLine)}>{children}</p>;
}

/** Label and description on the left, the control on the right. Stacks on a
 *  phone, where a right-hand column would leave the label ~150px wide. */
export function SettingRow({
  label,
  description,
  tags,
  wide = false,
  children,
}: {
  label: ReactNode;
  description?: ReactNode;
  tags?: ReactNode;
  /** A control that needs more room than a field (a checkbox list, a textarea). */
  wide?: boolean;
  children: ReactNode;
}) {
  return (
    <div {...stylex.props(s.row, wide && s.rowWide)}>
      <div {...stylex.props(s.rowText)}>
        <div {...stylex.props(s.rowLabel)}>
          {label}
          {tags}
        </div>
        {description && <p {...stylex.props(s.rowDesc)}>{description}</p>}
      </div>
      <div {...stylex.props(s.rowControl)}>{children}</div>
    </div>
  );
}

/* ── A row bound to one config key ──────────────────────────────────── */

export interface Choice {
  value: string;
  label: string;
}

/**
 * One `config_settings` key as a row. A select saves on change; a text field
 * saves on Enter (or Save) and reverts on Escape. An empty value deletes the
 * row, so the key falls back to its built-in default rather than holding "".
 */
export function ConfigKeyRow({
  setting,
  label,
  description,
  choices,
  unsetLabel = 'Default',
  mono = false,
  listId,
}: {
  setting: Setting | undefined;
  label?: string;
  description?: ReactNode;
  /** Render a select over these instead of a text field. '' is "unset". */
  choices?: readonly Choice[];
  unsetLabel?: string;
  mono?: boolean;
  /** A `<datalist>` id to suggest values from. */
  listId?: string;
}) {
  const toast = useToast();
  const value = setting?.value ?? '';
  const [draft, setDraft] = useState(value);
  const [busy, setBusy] = useState(false);
  useEffect(() => setDraft(value), [value]);

  if (!setting) return null;
  const key = setting.key;
  const dirty = draft !== value;

  async function save(next: string) {
    setBusy(true);
    try {
      const trimmed = next.trim();
      const res = trimmed
        ? await commitSetSetting({key, value: trimmed, allowManaged: false})
        : setting!.isSet
          ? await commitDeleteSetting({key, allowManaged: false})
          : null;
      if (res) toast.push(`${setting!.label}: ${res.note}`, 'success');
    } catch (e) {
      toast.push((e as Error).message || String(e), 'error');
      setDraft(value);
    } finally {
      setBusy(false);
    }
  }

  const tags = setting.restartRequired ? (
    <span
      {...stylex.props(badge.base, settingsBadge.warn)}
      title="Read once at startup: a change is stored now and applied when the server restarts."
    >
      needs restart
    </span>
  ) : null;

  let control: ReactNode;
  if (choices) {
    // A stored value the list doesn't offer (set from the CLI, or a model
    // since removed from the catalog) still shows, rather than reading as unset.
    const known = !value || choices.some((c) => c.value === value);
    control = (
      <select
        {...stylex.props(field.select, field.selectChrome, s.control, mono && s.mono)}
        value={draft}
        disabled={busy}
        onChange={(e) => {
          setDraft(e.target.value);
          void save(e.target.value);
        }}
      >
        <option value="">{unsetLabel}</option>
        {!known && <option value={value}>{value}</option>}
        {choices.map((c) => (
          <option key={c.value} value={c.value}>
            {c.label}
          </option>
        ))}
      </select>
    );
  } else {
    control = (
      <>
        <input
          {...stylex.props(field.input, s.control, mono && s.mono)}
          value={draft}
          disabled={busy}
          placeholder={setting.placeholder}
          list={listId}
          spellCheck={false}
          aria-label={label ?? setting.label}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && dirty) {
              e.preventDefault();
              void save(draft);
            } else if (e.key === 'Escape') {
              e.preventDefault();
              setDraft(value);
            }
          }}
        />
        {dirty && (
          <div {...stylex.props(s.dirtyActions)}>
            <button
              {...stylex.props(btn.base, btn.primary)}
              disabled={busy}
              onClick={() => void save(draft)}
            >
              Save
            </button>
            <button {...stylex.props(btn.base)} disabled={busy} onClick={() => setDraft(value)}>
              Revert
            </button>
            <span {...stylex.props(s.dirtyHint)}>Enter to save · Esc to revert</span>
          </div>
        )}
      </>
    );
  }

  return (
    <SettingRow label={label ?? setting.label} description={description} tags={tags}>
      {control}
    </SettingRow>
  );
}

const s = stylex.create({
  group: {display: 'flex', flexDirection: 'column', marginBlockEnd: 12},
  groupHead: {
    display: 'flex',
    alignItems: 'baseline',
    gap: 10,
    flexWrap: 'wrap',
    paddingBlockEnd: 6,
  },
  groupTitle: {margin: 0, fontSize: type.tBody, fontWeight: 600, color: colors.text},
  groupHint: {fontSize: type.tSmall, color: colors.textFaint},
  groupActions: {marginInlineStart: 'auto', display: 'flex', gap: 8, alignSelf: 'center'},
  // Rows stack by the width they get, not the viewport's: the app's own
  // sidebar and the settings nav take a varying share of the window.
  rows: {display: 'flex', flexDirection: 'column', containerType: 'inline-size'},
  emptyLine: {
    margin: 0,
    paddingBlock: 12,
    fontSize: type.tSmall,
    lineHeight: 1.5,
    color: colors.textDim,
    borderBlockStartWidth: 1,
    borderBlockStartStyle: 'solid',
    borderBlockStartColor: colors.border,
  },

  row: {
    display: 'grid',
    gridTemplateColumns: {
      default: 'minmax(0, 1fr) minmax(220px, 320px)',
      '@container (max-width: 560px)': 'minmax(0, 1fr)',
    },
    gap: {default: 24, '@container (max-width: 560px)': 8},
    alignItems: 'center',
    paddingBlock: 12,
    borderBlockStartWidth: 1,
    borderBlockStartStyle: 'solid',
    borderBlockStartColor: colors.border,
  },
  rowWide: {
    gridTemplateColumns: {
      default: 'minmax(0, 1fr) minmax(220px, 420px)',
      '@container (max-width: 560px)': 'minmax(0, 1fr)',
    },
    alignItems: 'start',
  },
  rowText: {minWidth: 0},
  rowLabel: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    flexWrap: 'wrap',
    fontSize: type.tBody,
    color: colors.text,
  },
  rowDesc: {
    marginBlock: '3px 0',
    fontSize: type.tSmall,
    lineHeight: 1.5,
    color: colors.textDim,
    maxWidth: 520,
  },
  rowControl: {display: 'flex', flexDirection: 'column', gap: 8, minWidth: 0},
  control: {width: '100%', minWidth: 0, boxSizing: 'border-box'},
  mono: {fontFamily: type.mono, fontSize: type.tUi},
  dirtyActions: {display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap'},
  dirtyHint: {fontSize: type.tSmall, color: colors.textDim},
});
