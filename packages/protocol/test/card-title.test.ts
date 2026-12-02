import { describe, expect, it } from 'vitest';
import { cardTitle, isDefaultTabName } from '../src/card-title.js';

describe('cardTitle', () => {
  it('a renamed one-pane tab is the title, its pane name hidden proof:session-names/card-title', () => {
    // The owner's case: tab w8:t28 renamed "EMPS Master", its one pane still named "emps-reliab".
    expect(cardTitle({ paneId: 'w8:p28', tabId: 'w8:t28', label: 'emps-reliab', tabName: 'EMPS Master', title: 'bash', tabPanes: 1 }))
      .toEqual({ title: 'EMPS Master', titleKind: 'tab', paneName: null });
  });

  it('a tab with several panes shows the pane name beside it only when it differs', () => {
    expect(cardTitle({ paneId: 'w1:p2', tabId: 'w1:t1', label: 'tests', tabName: 'shop', tabPanes: 2 }))
      .toEqual({ title: 'shop', titleKind: 'tab', paneName: 'tests' });
    expect(cardTitle({ paneId: 'w1:p2', tabId: 'w1:t1', label: 'shop', tabName: 'shop', tabPanes: 2 }).paneName).toBeNull();
    expect(cardTitle({ paneId: 'w1:p2', tabId: 'w1:t1', label: null, tabName: 'shop', tabPanes: 3 }).paneName).toBeNull();
  });

  it('a tab with its default name (its number) gives way to the pane', () => {
    expect(cardTitle({ paneId: 'w1:p3', tabId: 'w1:t3', label: 'api', tabName: '3', title: 'vim', tabPanes: 1 }))
      .toEqual({ title: 'api', titleKind: 'pane', paneName: null });
    expect(cardTitle({ paneId: 'w1:p3', tabId: 'w1:t3', label: null, tabName: '3', title: 'vim' }).title).toBe('vim');
    expect(cardTitle({ paneId: 'w1:p3', tabId: 'w1:t3', label: '', tabName: null, title: '' }).title).toBe('w1:p3');
  });

  it('an older server without tabPanes still shows a differing pane name', () => {
    expect(cardTitle({ paneId: 'w1:p1', tabId: 'w1:t1', label: 'a', tabName: 'b' }).paneName).toBe('a');
  });

  it('isDefaultTabName', () => {
    expect(isDefaultTabName('w2:t04', '4')).toBe(true);
    expect(isDefaultTabName('w2:t4', '5')).toBe(false);
    expect(isDefaultTabName(null, '1')).toBe(false);
  });
});
