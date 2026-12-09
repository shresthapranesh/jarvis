import * as stylex from '@stylexjs/stylex';
import {createFileRoute, Link, Outlet, useLocation} from '@tanstack/react-router';

import {QueryBoundary} from '../components/QueryBoundary';
import {SETTINGS_GROUPS, sectionFromPathname} from '../components/settings/sections';
import {page} from '../components/ui';
import {colors, layout, type} from '../theme/tokens.stylex';

// A layout route: `/settings` renders the chrome — the grouped section nav
// and the active section's title — and each section is a child route. The nav
// belongs to the layout, so it stays put while a section loads or re-mounts.
export const Route = createFileRoute('/settings')({component: SettingsLayout});

function SettingsLayout() {
  const active = sectionFromPathname(useLocation().pathname);

  return (
    <div {...stylex.props(s.root)}>
      <nav {...stylex.props(s.nav)} aria-label="Settings sections">
        <h1 {...stylex.props(s.title)}>Settings</h1>
        {SETTINGS_GROUPS.map((g) => (
          <div key={g.label} {...stylex.props(s.navGroup)}>
            <div {...stylex.props(s.navGroupLabel)}>{g.label}</div>
            {g.sections.map((sec) => (
              <Link
                key={sec.id}
                to={sec.to}
                {...stylex.props(s.navItem, sec.id === active.id && s.navItemActive)}
                aria-current={sec.id === active.id ? 'page' : undefined}
              >
                {sec.label}
              </Link>
            ))}
          </div>
        ))}
      </nav>

      <div {...stylex.props(s.body)}>
        <header {...stylex.props(s.header)}>
          <h2 {...stylex.props(s.sectionTitle)}>{active.label}</h2>
          <p {...stylex.props(page.subtitle)}>{active.subtitle}</p>
        </header>
        {/* Per section, so one section failing to load leaves the nav usable. */}
        <QueryBoundary
          key={active.id}
          label={`Failed to load ${active.label}`}
          fallback={<div {...stylex.props(page.empty)}>Loading…</div>}
        >
          <Outlet />
        </QueryBoundary>
      </div>
    </div>
  );
}

// Below this the nav becomes a strip above the section: beside the app's own
// sidebar, a second column leaves the section too narrow for its rows.
const NARROW = '@media (max-width: 1024px)';
const MOBILE = '@media (max-width: 768px)';

const s = stylex.create({
  // One scroller for the page; the nav pins inside it on desktop. On a phone
  // the nav becomes a strip of links above the section instead of a column.
  root: {
    height: '100%',
    overflowY: 'auto',
    display: 'grid',
    gridTemplateColumns: {default: '200px minmax(0, 1fr)', [NARROW]: 'minmax(0, 1fr)'},
    alignItems: 'start',
    columnGap: 40,
    paddingInline: {default: layout.pageGutter, [MOBILE]: 16},
    paddingBlockEnd: 48,
  },
  nav: {
    position: 'sticky',
    insetBlockStart: 0,
    zIndex: 3,
    backgroundColor: colors.bg,
    display: 'flex',
    flexDirection: {default: 'column', [NARROW]: 'row'},
    alignItems: {default: 'stretch', [NARROW]: 'center'},
    gap: {default: 0, [NARROW]: 4},
    paddingBlockStart: {default: layout.pageTop, [NARROW]: 12},
    paddingBlockEnd: {default: 0, [NARROW]: 8},
    overflowX: {default: null, [NARROW]: 'auto'},
    scrollbarWidth: 'none',
    marginInline: {default: 0, [MOBILE]: -16},
    paddingInline: {default: 0, [MOBILE]: 16},
  },
  title: {
    fontSize: {default: type.tPage, [NARROW]: type.tBody},
    fontWeight: 600,
    lineHeight: 1.3,
    marginBlock: {default: '0 12px', [NARROW]: 0},
    marginInline: {default: 0, [NARROW]: '0 8px'},
    paddingInline: {default: 10, [NARROW]: 0},
    color: colors.text,
    whiteSpace: 'nowrap',
  },
  navGroup: {
    display: 'flex',
    flexDirection: {default: 'column', [NARROW]: 'row'},
    gap: {default: 1, [NARROW]: 4},
    marginBlockStart: {default: 14, [NARROW]: 0},
  },
  navGroupLabel: {
    display: {default: 'block', [NARROW]: 'none'},
    fontSize: type.tMicro,
    color: colors.textFaint,
    paddingInline: 10,
    paddingBlockEnd: 4,
  },
  navItem: {
    display: 'block',
    paddingBlock: 6,
    paddingInline: 10,
    borderRadius: 6,
    fontSize: type.tUi,
    color: {default: colors.textDim, ':hover': colors.text},
    backgroundColor: {default: 'transparent', ':hover': colors.surface},
    textDecoration: 'none',
    whiteSpace: 'nowrap',
    transition: 'color 0.14s ease, background 0.14s ease',
  },
  navItemActive: {
    color: {default: colors.text, ':hover': colors.text},
    backgroundColor: {default: colors.surface2, ':hover': colors.surface2},
    fontWeight: 500,
  },
  body: {
    minWidth: 0,
    maxWidth: 920,
    display: 'flex',
    flexDirection: 'column',
    gap: 20,
    paddingBlockStart: {default: layout.pageTop, [NARROW]: 8},
  },
  header: {display: 'flex', flexDirection: 'column', gap: 4},
  sectionTitle: {
    margin: 0,
    fontSize: type.tPage,
    fontWeight: 600,
    lineHeight: 1.3,
    color: colors.text,
  },
});
