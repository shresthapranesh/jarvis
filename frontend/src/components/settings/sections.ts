/* ── The Settings section registry ─────────────────────────────────────
   One entry per child route under `/settings`, shown as a grouped nav down
   the left. A section is a *route*, not component state: it belongs in the
   URL so it can be linked and survive a reload, and so the nav can live in
   the `/settings` layout route instead of being re-mounted by each section.

   Sections are grouped by what you are configuring rather than by where a
   value is stored: every key in `config_settings` is edited on the section
   that owns its feature, and Advanced is only the raw editor over all of them. */

export type SettingsSectionId =
  | 'models'
  | 'tools'
  | 'approvals'
  | 'browser'
  | 'bots'
  | 'general'
  | 'advanced';

export interface SettingsSectionInfo {
  id: SettingsSectionId;
  to: string;
  label: string;
  /** One line under the section title. Detail belongs in the rows. */
  subtitle: string;
}

export interface SettingsGroup {
  label: string;
  sections: readonly SettingsSectionInfo[];
}

export const SETTINGS_GROUPS: readonly SettingsGroup[] = [
  {
    label: 'Agent',
    sections: [
      {
        id: 'models',
        to: '/settings/models',
        label: 'Models',
        subtitle: 'Which model does what, and where the models come from.',
      },
      {
        id: 'tools',
        to: '/settings/tools',
        label: 'Tools and MCP',
        subtitle: 'What the agent can use, including tools from MCP servers you connect.',
      },
      {
        id: 'approvals',
        to: '/settings/approvals',
        label: 'Approvals',
        subtitle: 'What waits for your go-ahead before the agent does it.',
      },
      {
        id: 'browser',
        to: '/settings/browser',
        label: 'Browser',
        subtitle: 'The Chromium browser the agent drives for pages that need one.',
      },
    ],
  },
  {
    label: 'Channels',
    sections: [
      {
        id: 'bots',
        to: '/settings/bots',
        label: 'Bots and notifications',
        subtitle: 'Who may talk to the Telegram and Discord bots, and where Jarvis sends updates.',
      },
    ],
  },
  {
    label: 'System',
    sections: [
      {
        id: 'general',
        to: '/settings/general',
        label: 'General',
        subtitle: 'Settings that apply to the whole server.',
      },
      {
        id: 'advanced',
        to: '/settings/advanced',
        label: 'Advanced',
        subtitle: 'Every stored config key, as jarvis-edge config reads and writes them.',
      },
    ],
  },
];

export const SETTINGS_SECTIONS: readonly SettingsSectionInfo[] = SETTINGS_GROUPS.flatMap(
  (g) => g.sections,
);

/** The section a pathname is under. Falls back to the first, which is also
 *  where `/settings` itself redirects. */
export function sectionFromPathname(pathname: string): SettingsSectionInfo {
  return SETTINGS_SECTIONS.find((s) => pathname.startsWith(s.to)) ?? SETTINGS_SECTIONS[0];
}

/** Where a key's `managedBy` (the server's owner name) is edited now. The
 *  server's names predate the regrouping and are pinned by its recordings,
 *  so they are mapped here rather than renamed there. */
export function sectionForOwner(managedBy: string): SettingsSectionInfo | null {
  const id: SettingsSectionId | null =
    managedBy === 'Models'
      ? 'models'
      : managedBy === 'Tools' || managedBy === 'MCP servers'
        ? 'tools'
        : null;
  return SETTINGS_SECTIONS.find((s) => s.id === id) ?? null;
}
