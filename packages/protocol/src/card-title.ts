/**
 * What a session card on the home view is called (plan session-names,
 * item card-title; owner bug 2026-11-26: a tab renamed "EMPS Master" still
 * showed its one pane's own name "emps-reliab").
 *
 * The rule, the same on the web dashboard and the phone's Home:
 *
 *   - A tab the user named (its name is not the runner's default, the tab
 *     number) is the card's title. The pane's own name is shown beside it
 *     only when the tab holds more than one pane and the name differs, so
 *     two panes of one tab can be told apart.
 *   - A tab that still has its default name gives way to the pane: its name,
 *     else its title, else its id.
 *
 * `titleKind` says which name the title is, so a rename from the card edits
 * that one (item card-edit). The dashboard sends `titleKind` and `tabPanes`
 * on every pane (server/machines.ts); a client that sees `titleKind` knows
 * the server follows this rule. Without `tabPanes` (an older server) the
 * pane count is unknown and a differing pane name is shown, so nothing a
 * user set is hidden.
 *
 * No imports: the phone loads this file straight from the source tree.
 */

export type CardTitleKind = 'tab' | 'pane';

export interface CardTitleInput {
  paneId: string;
  tabId?: string | null;
  /** The pane's terminal title. */
  title?: string | null;
  /** The pane's own name (pane.rename); null when none. */
  label?: string | null;
  /** The tab's name (tab.rename), or the runner's default (its number). */
  tabName?: string | null;
  /** How many live panes the tab holds; absent from older servers. */
  tabPanes?: number | null;
}

export interface CardTitle {
  /** The card's title. */
  title: string;
  /** Which name the title is: the tab's or the pane's. */
  titleKind: CardTitleKind;
  /** The pane's own name, shown beside a tab title; null when not shown. */
  paneName: string | null;
}

const trimmed = (v: string | null | undefined) => (typeof v === 'string' ? v.trim() : '');

/** Whether `name` is a tab's default name: its number (`w1:t3` → `3`). */
export function isDefaultTabName(tabId: string | null | undefined, name: string): boolean {
  const m = /:t(\d+)$/.exec(trimmed(tabId))?.[1];
  return m !== undefined && name === String(Number(m));
}

export function cardTitle(p: CardTitleInput): CardTitle {
  const tab = trimmed(p.tabName);
  const pane = trimmed(p.label);
  if (tab && !isDefaultTabName(p.tabId, tab)) {
    const several = typeof p.tabPanes === 'number' ? p.tabPanes > 1 : true;
    return { title: tab, titleKind: 'tab', paneName: several && pane && pane !== tab ? pane : null };
  }
  return { title: pane || trimmed(p.title) || p.paneId, titleKind: 'pane', paneName: null };
}

export interface CardRenameInput {
  paneId: string;
  tabId?: string | null;
  label?: string | null;
  tabName?: string | null;
  /** The server's `titleKind`; absent from servers older than card-title. */
  titleKind?: CardTitleKind | null;
}

export interface CardRenameTarget {
  kind: CardTitleKind;
  /** The tab's or the pane's id, what the rename PATCH addresses. */
  id: string;
  /** The name the editor starts from. */
  current: string;
}

/**
 * What the card's ✎ renames (plan session-names, item card-edit): the name the
 * card shows. A card titled by its tab renames the tab; any other renames the
 * pane. Gated on the server's `titleKind`: a server that does not send it
 * (older than card-title) keeps the old behaviour, the pane.
 */
export function cardRenameTarget(p: CardRenameInput): CardRenameTarget {
  const tabId = trimmed(p.tabId);
  if (p.titleKind === 'tab' && tabId) return { kind: 'tab', id: tabId, current: trimmed(p.tabName) };
  return { kind: 'pane', id: p.paneId, current: trimmed(p.label) };
}
