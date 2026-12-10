import { thumbHashToDataURL } from 'thumbhash';
import { api } from '../api/client';

/** One file of a set as `GET /api/v2/photosets/{id}` lists it (and a list item's cover). */
export interface PhotoFile {
  f: string;
  w?: number;
  h?: number;
  bytes?: number;
  thumbhash?: string;
  exif_dt?: string;
  dur?: number;
  animated?: boolean;
  video?: boolean;
}

export interface PhotosetItem {
  id: number;
  rel: string;
  brand: string;
  brand_name: string;
  title: string;
  issue: number | null;
  date: string | null;
  models: string[];
  images: number;
  videos: number;
  bytes: number;
  cover: PhotoFile;
  preview_video: string | null;
  derived_at: string | null;
}

export interface PhotosetDetail extends PhotosetItem {
  files: PhotoFile[];
  source: unknown;
  path_115: string | null;
  declared_count: number | null;
  errors: number;
  neighbours: { prev: number | null; next: number | null };
}

export interface PhotosetPage {
  total: number;
  offset: number;
  limit: number;
  items: PhotosetItem[];
}

export interface PhotosetBrand {
  slug: string;
  name: string;
  sets: number;
  images: number;
}

export interface PhotosetLibrary {
  enabled: boolean;
  files_base: string;
  originals_base: string;
  sets: number;
  images: number;
  brands: PhotosetBrand[];
  scan: {
    running: boolean;
    finished_at: string | null;
    millis: number;
    last: { sets: number; added: number; updated: number; removed: number; failed: number; error: string | null } | null;
  };
}

export type SortKey = 'new' | 'old' | 'issue' | 'issue_asc' | 'date' | 'images' | 'random';

export const SORTS: { key: SortKey; label: string }[] = [
  { key: 'new', label: '最新入库' },
  { key: 'issue', label: '期号 ↓' },
  { key: 'issue_asc', label: '期号 ↑' },
  { key: 'date', label: '发布日期' },
  { key: 'images', label: '张数最多' },
  { key: 'random', label: '随机' },
  { key: 'old', label: '最早入库' },
];

export interface ListFilters {
  brand: string;
  q: string;
  sort: SortKey;
  seed: string;
}

export function listPath(filters: ListFilters, offset: number, limit: number): string {
  const params = new URLSearchParams();
  if (filters.brand) params.set('brand', filters.brand);
  if (filters.q) params.set('q', filters.q);
  params.set('sort', filters.sort);
  if (filters.sort === 'random') params.set('seed', filters.seed);
  params.set('offset', String(offset));
  params.set('limit', String(limit));
  return `/api/v2/photosets?${params.toString()}`;
}

export const fetchLibrary = () => api.get<PhotosetLibrary>('/api/v2/photosets/library');
export const fetchPage = (filters: ListFilters, offset: number, limit: number) =>
  api.get<PhotosetPage>(listPath(filters, offset, limit));
export const fetchDetail = (id: number) => api.get<PhotosetDetail>(`/api/v2/photosets/${id}`);

// The derivative and original URLs. The library answer names the prefixes; these are the
// deployment's, used until it has arrived.
let filesBase = '/photosets/d';
let originalsBase = '/photosets/o';

export function setBases(library: Pick<PhotosetLibrary, 'files_base' | 'originals_base'>): void {
  filesBase = library.files_base;
  originalsBase = library.originals_base;
}

function encodePath(path: string): string {
  return path.split('/').map(encodeURIComponent).join('/');
}

/** `t` 640 px wide AVIF (a video's poster too), `p` 2048 px AVIF, `v` a video's short preview. */
export function derivedUrl(rel: string, tier: 't' | 'p' | 'v', file: string): string {
  const extension = tier === 'v' ? '.mp4' : '.avif';
  return `${filesBase}/${encodePath(rel)}/${tier}/${encodePath(file)}${extension}`;
}

/** The original on 115, read through CloudDrive: only on an explicit click. */
export function originalUrl(rel: string, file: string): string {
  return `${originalsBase}/${encodePath(rel)}/${encodePath(file)}`;
}

const placeholders = new Map<string, string>();

/** The ThumbHash placeholder as a data URL, decoded once per hash. */
export function placeholder(hash: string | undefined): string | undefined {
  if (!hash) return undefined;
  let url = placeholders.get(hash);
  if (url === undefined) {
    try {
      const bytes = Uint8Array.from(atob(hash), (char) => char.charCodeAt(0));
      url = thumbHashToDataURL(bytes);
    } catch {
      url = '';
    }
    if (placeholders.size > 4000) placeholders.clear();
    placeholders.set(hash, url);
  }
  return url || undefined;
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
  if (bytes >= 1024 ** 2) return `${Math.round(bytes / 1024 ** 2)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

/** "No.0043" for a numbered set, else nothing. */
export function issueLabel(item: Pick<PhotosetItem, 'issue'>): string {
  return item.issue === null ? '' : `No.${String(item.issue).padStart(4, '0')}`;
}

/** The title without the brand and issue the card already shows. */
export function shortTitle(item: PhotosetItem): string {
  if (item.models.length) return item.models.join(' · ');
  return item.title;
}
