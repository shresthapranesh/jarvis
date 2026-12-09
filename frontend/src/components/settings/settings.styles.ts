import * as stylex from '@stylexjs/stylex';

import {channels, colors, type} from '../../theme/tokens.stylex';

/* ── Styles for the Settings screens ───────────────────────────────────
   The layout (grouped nav, section title) is `routes/settings.tsx`, and the
   two-column rows are `SettingRow.tsx`; everything here is what the
   sections add on top — the tool policy rows, the config editors, the
   model grid and the sync report. */

export const settings = stylex.create({
  /** A list- or grid-bodied group on a settings section (catalog, servers). */
  group: {marginBlockEnd: 12},

  /** Buttons that ride along a section heading, pushed to its right edge. */
  sectionActions: {marginInlineStart: 'auto', display: 'flex', gap: 8, fontWeight: 400},

  /** A badge that is also a link (Advanced: where a managed key is edited). */
  badgeLink: {textDecoration: 'none', color: {default: colors.textDim, ':hover': colors.text}},

  /** An icon action that rides along a row's badge line, pushed to the right. */
  rowHeadAction: {marginInlineStart: 'auto'},

  mono: {fontFamily: type.mono, fontSize: type.tUi},
  channelName: {display: 'inline-flex', alignItems: 'center', gap: 8},
  toolChips: {
    display: 'flex',
    flexWrap: 'wrap',
    gap: 5,
    paddingBlockStart: 8,
    paddingBlockEnd: 2,
  },

  filterRow: {display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center'},
  search: {
    flexGrow: 1,
    flexShrink: 1,
    flexBasis: 220,
    maxWidth: 340,
    display: 'flex',
    alignItems: 'center',
    gap: 7,
    paddingInline: 10,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {default: 'transparent', ':focus-within': colors.borderStrong},
    borderRadius: 3,
    backgroundColor: colors.surface2,
    color: colors.textDim,
  },
  searchInput: {
    flex: 1,
    minWidth: 0,
    borderStyle: 'none',
    outline: 'none',
    backgroundColor: 'transparent',
    color: colors.text,
    fontSize: type.tUi,
    fontFamily: 'inherit',
    paddingBlock: 8,
    paddingInline: 0,
    '::placeholder': {color: colors.textDim},
  },
  filterSelect: {flexGrow: 0, flexShrink: 0, flexBasis: 160},

  /** A one-line label / value pair in an editor form. */
  formRow: {display: 'flex', gap: 10},
  formFixed: {flexGrow: 0, flexShrink: 0, flexBasis: 'auto'},
  formGrow: {flex: 1, minWidth: 0},
  kvRow: {display: 'flex', gap: 6, alignItems: 'center'},
  kvKey: {flexGrow: 0, flexShrink: 0, flexBasis: 160},
  kvValue: {flex: 1, minWidth: 0},
  secretSaved: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    flex: 1,
    minWidth: 0,
    color: colors.textDim,
    fontSize: type.tUi,
  },
  addRowBtn: {alignSelf: 'flex-start'},

  configPre: {
    margin: 0,
    paddingBlock: 10,
    paddingInline: 12,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    borderRadius: 3,
    backgroundColor: colors.surface,
    fontFamily: type.mono,
    fontSize: type.tSmall,
    lineHeight: 1.5,
    color: colors.textDim,
    overflow: 'auto',
    maxHeight: 160,
    whiteSpace: 'pre-wrap',
    overflowWrap: 'anywhere',
  },

  /** The one-click server presets above the MCP add form. */
  presetStrip: {
    display: 'grid',
    gridTemplateColumns: 'repeat(auto-fill, minmax(140px, 1fr))',
    gap: 6,
  },
  preset: {
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
    paddingBlock: 8,
    paddingInline: 10,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    borderRadius: 3,
    backgroundColor: {default: colors.surface, ':hover': colors.surface2},
    cursor: 'pointer',
    textAlign: 'left',
    fontFamily: 'inherit',
    transition: 'background 0.14s ease',
  },
  presetName: {fontSize: type.tUi, fontWeight: 600, color: colors.text},
  presetDesc: {fontSize: type.tMicro, color: colors.textDim, lineHeight: 1.3},
});

/** The models grid on Settings → Models. */
export const models = stylex.create({
  grid: {
    listStyle: 'none',
    margin: 0,
    padding: 0,
    display: 'grid',
    gridTemplateColumns: 'repeat(auto-fill, minmax(240px, 1fr))',
    gap: 8,
  },
  card: {gap: 6},
  id: {fontFamily: type.mono, fontSize: type.tUi, overflowWrap: 'anywhere'},
  // A model card leads with its readable label; the catalog id is the
  // secondary, copyable line under it.
  name: {fontFamily: type.body, minWidth: 0, flexShrink: 1},
  idLine: {fontFamily: type.mono, fontSize: type.tSmall, overflowWrap: 'anywhere'},
  /** The single "which model is the default" control, in the filter row. */
  /** A select filling a settings row's control column. */
  rowSelect: {width: '100%', minWidth: 0},
  window: {color: colors.textDim, fontSize: type.tSmall, whiteSpace: 'nowrap'},
});

/** Settings → Models → Sync: the drift report. */
export const sync = stylex.create({
  modal: {display: 'flex', flexDirection: 'column', maxHeight: 'min(84vh, 820px)'},
  controls: {
    display: 'flex',
    gap: 8,
    alignItems: 'center',
    flexWrap: 'wrap',
    paddingBlockEnd: 4,
  },
  providerSelect: {flexGrow: 0, flexShrink: 1, flexBasis: 240},
  check: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    fontSize: type.tUi,
    color: colors.textDim,
    cursor: 'pointer',
    whiteSpace: 'nowrap',
  },
  note: {display: 'flex', alignItems: 'center', gap: 6, margin: 0},
  noteWarn: {color: colors.warn, fontSize: type.tUi},

  // The report is the scrolling region — the controls above and the add
  // button below stay reachable no matter how much drift a provider reports.
  body: {flexGrow: 1, flexShrink: 1, flexBasis: 'auto', overflowY: 'auto', minHeight: 120},
  section: {
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
    paddingBlock: 10,
  },
  heading: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    margin: 0,
    fontSize: type.tBody,
    fontWeight: 600,
    color: colors.text,
  },
  finding: {display: 'flex', flexDirection: 'column', gap: 4},
  findingTitle: {fontSize: type.tUi, color: colors.textDim},
  plain: {
    listStyle: 'none',
    margin: 0,
    padding: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },
  plainItem: {display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', fontSize: type.tUi},
  reason: {color: colors.textDim, fontSize: type.tSmall, overflowWrap: 'anywhere'},
  /** The apply button on a context-window finding, pushed to the row's end. */
  rowEndBtn: {marginInlineStart: 'auto'},

  filter: {display: 'flex', gap: 10, alignItems: 'center', flexWrap: 'wrap'},
  list: {
    listStyle: 'none',
    margin: 0,
    padding: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 1,
  },
  row: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    paddingBlock: 6,
    paddingInline: 10,
    borderRadius: 3,
    backgroundColor: {default: null, ':hover': colors.surface2},
  },
  rowMain: {display: 'flex', alignItems: 'center', gap: 8, flex: 1, minWidth: 0, cursor: 'pointer'},
  rowLabel: {
    color: colors.textDim,
    fontSize: type.tUi,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  rowMeta: {display: 'flex', alignItems: 'center', gap: 6, marginInlineStart: 'auto'},
});

/** Settings → Tools: one row per tool, grouped by family then server. */
export const tools = stylex.create({
  intro: {margin: 0, fontSize: type.tSmall, lineHeight: 1.5, color: colors.textDim, maxWidth: 640},
  kind: {marginBlockStart: 18},
  kindTitle: {
    display: 'flex',
    alignItems: 'baseline',
    gap: 10,
    flexWrap: 'wrap',
    marginBlock: '0 8px',
    fontSize: type.tBody,
    fontWeight: 600,
    color: colors.text,
  },
  kindBlurb: {fontSize: type.tSmall, fontWeight: 400, color: colors.textDim},
  // Was `.tool-group + .tool-group` — a sibling combinator, so the gap moves
  // onto the group itself and the first one is exempted.
  group: {marginBlockStart: {default: 10, ':first-child': 0}},
  groupName: {
    fontFamily: type.mono,
    fontSize: type.tSmall,
    color: colors.textDim,
    paddingBlock: 4,
  },
  list: {
    listStyle: 'none',
    margin: 0,
    padding: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },

  row: {
    display: 'flex',
    alignItems: 'flex-start',
    justifyContent: 'space-between',
    gap: 14,
    paddingBlock: 8,
    paddingInline: 12,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    borderRadius: 3,
    backgroundColor: colors.surface,
  },
  rowOff: {opacity: 0.55},
  /**
   * The config row stacks instead: a JSON blob or a comma list needs the
   * full width, unlike the two checkboxes a tool row carries.
   */
  rowStacked: {flexDirection: 'column', alignItems: 'stretch'},
  rowMain: {minWidth: 0},
  rowHead: {display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap'},
  rowName: {
    fontFamily: type.mono,
    fontSize: type.tUi,
    color: colors.text,
    overflowWrap: 'anywhere',
  },
  rowDesc: {marginBlock: '3px 0', fontSize: type.tSmall, lineHeight: 1.45, color: colors.textDim},
  rowControls: {display: 'flex', gap: 12, flexGrow: 0, flexShrink: 0, paddingBlockStart: 2},

  toggle: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 5,
    fontSize: type.tSmall,
    color: colors.textDim,
    cursor: 'pointer',
    userSelect: 'none',
    whiteSpace: 'nowrap',
  },
  toggleInput: {cursor: {default: 'pointer', ':disabled': 'not-allowed'}},
});

/** The config-key row's "add a new key" strip. */
export const configNew = stylex.create({
  root: {
    display: 'flex',
    gap: 8,
    flexWrap: 'wrap',
    alignItems: 'center',
    marginBlockEnd: 12,
    paddingBlock: 10,
    paddingInline: 12,
    backgroundColor: colors.surface,
    borderRadius: 3,
  },
  input: {flexGrow: 1, flexShrink: 1, flexBasis: 200, width: 'auto'},
});

/** Extra `badge` variants only the settings tabs use. */
export const settingsBadge = stylex.create({
  warn: {
    backgroundColor: `rgba(${channels.warn}, 0.12)`,
    color: colors.warn,
  },
});
