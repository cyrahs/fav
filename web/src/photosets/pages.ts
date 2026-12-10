import { useCallback, useEffect, useRef, useSyncExternalStore } from 'react';
import { type ListFilters, type PhotosetItem, fetchPage } from './api';

export const PAGE_SIZE = 120;

/**
 * The gallery's rows, fetched page by page as they scroll into view (any page, not only
 * the next one, so dragging the scrollbar to the middle loads the middle). Kept per filter
 * outside React, so coming back from a set shows the same rows at once.
 */
class PagedList {
  total: number | null = null;
  error: unknown = null;
  private readonly pages = new Map<number, PhotosetItem[]>();
  private readonly loading = new Set<number>();
  private readonly listeners = new Set<() => void>();
  private version = 0;
  loadedAt = Date.now();

  constructor(private readonly filters: ListFilters) {}

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  snapshot = () => this.version;

  private changed() {
    this.version += 1;
    this.listeners.forEach((listener) => listener());
  }

  item(index: number): PhotosetItem | undefined {
    return this.pages.get(Math.floor(index / PAGE_SIZE))?.[index % PAGE_SIZE];
  }

  /** Fetch every page that holds an index in [start, end). */
  ensure(start: number, end: number) {
    const last = this.total === null ? 0 : Math.max(0, Math.ceil(this.total / PAGE_SIZE) - 1);
    const first = Math.max(0, Math.floor(start / PAGE_SIZE));
    const until = this.total === null ? 0 : Math.min(last, Math.floor(Math.max(start, end - 1) / PAGE_SIZE));
    for (let page = first; page <= Math.max(first, until); page += 1) {
      if (this.pages.has(page) || this.loading.has(page)) continue;
      if (this.total !== null && page > last) continue;
      this.loading.add(page);
      fetchPage(this.filters, page * PAGE_SIZE, PAGE_SIZE)
        .then((answer) => {
          this.total = answer.total;
          this.pages.set(page, answer.items);
          this.error = null;
        })
        .catch((error: unknown) => {
          this.error = error;
        })
        .finally(() => {
          this.loading.delete(page);
          this.changed();
        });
    }
  }
}

const lists = new Map<string, PagedList>();
/** Older than this, a remembered list is fetched again (new sets arrive all day). */
const STALE_MS = 10 * 60 * 1000;

function listFor(key: string, filters: ListFilters): PagedList {
  let list = lists.get(key);
  if (!list || Date.now() - list.loadedAt > STALE_MS) {
    list = new PagedList(filters);
    lists.set(key, list);
    if (lists.size > 12) lists.delete(lists.keys().next().value as string);
  }
  return list;
}

/** Forget every remembered list (after a rescan). */
export function resetLists() {
  lists.clear();
}

export function usePagedList(filters: ListFilters) {
  const key = JSON.stringify(filters);
  const listRef = useRef<{ key: string; list: PagedList } | null>(null);
  if (!listRef.current || listRef.current.key !== key) {
    listRef.current = { key, list: listFor(key, filters) };
  }
  const list = listRef.current.list;
  const version = useSyncExternalStore(list.subscribe, list.snapshot);
  useEffect(() => {
    if (list.total === null) list.ensure(0, PAGE_SIZE);
  }, [list]);
  const ensure = useCallback((start: number, end: number) => list.ensure(start, end), [list]);
  return { key, version, total: list.total, error: list.error, item: (index: number) => list.item(index), ensure };
}
