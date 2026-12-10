import { useQuery, useQueryClient } from '@tanstack/react-query';
import { memo, useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Link, useLocation, useNavigate, useSearchParams } from 'react-router-dom';
import { api } from '../api/client';
import { Logo } from '../components/Logo';
import {
  type ListFilters,
  type PhotosetItem,
  SORTS,
  type SortKey,
  derivedUrl,
  fetchLibrary,
  formatBytes,
  issueLabel,
  placeholder,
  setBases,
  shortTitle,
} from '../photosets/api';
import { resetLists, usePagedList } from '../photosets/pages';

const GAP = 12;
const CAPTION = 46;

function useFilters(): [ListFilters, (change: Partial<ListFilters>) => void] {
  const [params, setParams] = useSearchParams();
  const sortParam = params.get('sort') as SortKey | null;
  const filters: ListFilters = {
    brand: params.get('brand') ?? '',
    q: params.get('q') ?? '',
    sort: SORTS.some((sort) => sort.key === sortParam) ? (sortParam as SortKey) : 'new',
    seed: params.get('seed') ?? '',
  };
  const update = useCallback(
    (change: Partial<ListFilters>) => {
      setParams(
        (current) => {
          const next = new URLSearchParams(current);
          for (const [name, value] of Object.entries(change)) {
            if (value) next.set(name, value);
            else next.delete(name);
          }
          if (next.get('sort') === 'new') next.delete('sort');
          if (next.get('sort') !== 'random') next.delete('seed');
          window.scrollTo(0, 0);
          return next;
        },
        { replace: true },
      );
    },
    [setParams],
  );
  return [filters, update];
}

/** Width of the element, kept current. */
function useWidth(ref: React.RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(() => Math.min(window.innerWidth, 1880) - 32);
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return undefined;
    setWidth(element.clientWidth);
    const observer = new ResizeObserver(() => setWidth(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  }, [ref]);
  return width;
}

/** The window's scroll position and height, at most once a frame. */
function useViewport(): { top: number; height: number } {
  const [viewport, setViewport] = useState(() => ({ top: window.scrollY, height: window.innerHeight }));
  useEffect(() => {
    let frame = 0;
    const update = () => {
      if (frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        setViewport({ top: window.scrollY, height: window.innerHeight });
      });
    };
    window.addEventListener('scroll', update, { passive: true });
    window.addEventListener('resize', update);
    return () => {
      window.removeEventListener('scroll', update);
      window.removeEventListener('resize', update);
      cancelAnimationFrame(frame);
    };
  }, []);
  return viewport;
}

const SetCard = memo(function SetCard({
  item,
  width,
  imageHeight,
  showBrand,
}: {
  item: PhotosetItem;
  width: number;
  imageHeight: number;
  showBrand: boolean;
}) {
  const [hover, setHover] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const timer = useRef<number>(0);
  const cover = item.cover;
  const issue = issueLabel(item);
  return (
    <Link
      to={`/s/${item.id}`}
      state={{ fromGallery: true }}
      className="ps-card"
      style={{ width }}
      onMouseEnter={() => {
        if (!item.preview_video) return;
        timer.current = window.setTimeout(() => setHover(true), 180);
      }}
      onMouseLeave={() => {
        window.clearTimeout(timer.current);
        setHover(false);
      }}
    >
      <div
        className="ps-cover"
        style={{ height: imageHeight, backgroundImage: placeholderImage(cover.thumbhash) }}
      >
        {cover.f && (
          <img
            src={derivedUrl(item.rel, 't', cover.f)}
            alt=""
            decoding="async"
            draggable={false}
            className={loaded ? 'loaded' : undefined}
            onLoad={() => setLoaded(true)}
          />
        )}
        {hover && item.preview_video && (
          <video src={derivedUrl(item.rel, 'v', item.preview_video)} muted autoPlay loop playsInline />
        )}
        <span className="ps-badges">
          <span className="ps-badge">{item.images}P</span>
          {item.videos > 0 && <span className="ps-badge video">▶ {item.videos}</span>}
        </span>
      </div>
      <div className="ps-caption" title={item.title}>
        <div className="ps-caption-main">{shortTitle(item)}</div>
        <div className="ps-caption-sub">
          {showBrand && <span>{item.brand_name.split(' ')[0] || item.brand}</span>}
          {issue && <span>{issue}</span>}
          {item.date && <span>{item.date}</span>}
          <span>{formatBytes(item.bytes)}</span>
        </div>
      </div>
    </Link>
  );
});

function placeholderImage(hash: string | undefined): string | undefined {
  const url = placeholder(hash);
  return url ? `url("${url}")` : undefined;
}

function SkeletonCard({ width, imageHeight }: { width: number; imageHeight: number }) {
  return (
    <div className="ps-card skeleton" style={{ width }}>
      <div className="ps-cover" style={{ height: imageHeight }} />
      <div className="ps-caption" />
    </div>
  );
}

const SCROLL_KEY = 'fav.gallery.scroll';
/** The gallery address a set's "← 写真" goes back to. */
export const GALLERY_URL_KEY = 'fav.gallery.url';

export function GalleryPage() {
  const [filters, setFilters] = useFilters();
  const library = useQuery({ queryKey: ['photoset-library'], queryFn: fetchLibrary, staleTime: 60_000 });
  useEffect(() => {
    if (library.data) setBases(library.data);
  }, [library.data]);
  const list = usePagedList(filters);
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  const [search, setSearch] = useState(filters.q);
  // Follow the URL (back, a model link) without undoing what is being typed: "moon " is
  // still "moon" to the list.
  useEffect(() => setSearch((typed) => (typed.trim() === filters.q ? typed : filters.q)), [filters.q]);
  useEffect(() => {
    if (search.trim() === filters.q) return undefined;
    const timer = window.setTimeout(() => setFilters({ q: search.trim() }), 300);
    return () => window.clearTimeout(timer);
  }, [search, filters.q, setFilters]);

  const gridRef = useRef<HTMLDivElement>(null);
  const width = useWidth(gridRef);
  const viewport = useViewport();

  const minCard = width < 560 ? 150 : 196;
  const columns = Math.max(2, Math.floor((width + GAP) / (minCard + GAP)));
  const cardWidth = Math.floor((width - GAP * (columns - 1)) / columns);
  const imageHeight = Math.round(cardWidth * 1.5);
  const rowHeight = imageHeight + CAPTION + GAP;
  const total = list.total ?? 0;
  const rows = Math.ceil(total / columns);

  const [gridTop, setGridTop] = useState(0);
  useLayoutEffect(() => {
    const element = gridRef.current;
    if (element) setGridTop(element.getBoundingClientRect().top + window.scrollY);
  }, [width, library.data, list.total]);

  const firstRow = Math.max(0, Math.floor((viewport.top - gridTop) / rowHeight) - 2);
  const lastRow = Math.min(rows - 1, Math.ceil((viewport.top + viewport.height - gridTop) / rowHeight) + 3);
  const { ensure } = list;
  useEffect(() => {
    if (rows > 0) ensure(firstRow * columns, (lastRow + 4) * columns);
  }, [ensure, firstRow, lastRow, columns, rows]);

  // Back from a set: the same place in the same list. The position is saved as it changes
  // (an unmount is too late: the next page has scrolled the window by then).
  const restored = useRef(false);
  useLayoutEffect(() => {
    if (restored.current || list.total === null) return;
    restored.current = true;
    const saved = sessionStorage.getItem(SCROLL_KEY);
    if (saved) {
      const { key, top } = JSON.parse(saved) as { key: string; top: number };
      if (key === list.key) window.scrollTo(0, top);
    }
  }, [list.total, list.key]);
  useEffect(() => {
    if (restored.current) {
      sessionStorage.setItem(SCROLL_KEY, JSON.stringify({ key: list.key, top: viewport.top }));
    }
  }, [list.key, viewport.top]);
  const location = useLocation();
  useEffect(() => {
    sessionStorage.setItem(GALLERY_URL_KEY, location.pathname + location.search);
  }, [location.pathname, location.search]);

  const cards: React.ReactNode[] = [];
  for (let row = firstRow; row <= lastRow; row += 1) {
    for (let column = 0; column < columns; column += 1) {
      const index = row * columns + column;
      if (index >= total) break;
      const item = list.item(index);
      const style = {
        transform: `translate(${column * (cardWidth + GAP)}px, ${row * rowHeight}px)`,
      };
      cards.push(
        <div key={index} className="ps-cell" style={style}>
          {item ? (
            <SetCard key={item.id} item={item} width={cardWidth} imageHeight={imageHeight} showBrand={!filters.brand} />
          ) : (
            <SkeletonCard width={cardWidth} imageHeight={imageHeight} />
          )}
        </div>,
      );
    }
  }

  const brands = library.data?.brands ?? [];
  const rescan = async () => {
    await api.post('/api/v2/photosets/rescan', {});
    window.setTimeout(() => {
      resetLists();
      void queryClient.invalidateQueries({ queryKey: ['photoset-library'] });
      navigate(0);
    }, 3000);
  };

  return (
    <div className="gallery">
      <header className="ps-top">
        <Link to="/" className="brand" onClick={() => setFilters({ brand: '', q: '', sort: 'new' })}>
          <Logo />
          写真
        </Link>
        <input
          type="search"
          className="ps-search"
          placeholder="搜索模特、标题、期号…"
          value={search}
          onChange={(event) => setSearch(event.target.value)}
        />
        <select
          className="ps-select"
          value={filters.sort}
          onChange={(event) => {
            const sort = event.target.value as SortKey;
            setFilters({ sort, seed: sort === 'random' ? String(Date.now() % 100000) : '' });
          }}
        >
          {SORTS.map((sort) => (
            <option key={sort.key} value={sort.key}>
              {sort.label}
            </option>
          ))}
        </select>
        {filters.sort === 'random' && (
          <button type="button" className="ghost" onClick={() => setFilters({ seed: String(Date.now() % 100000) })}>
            换一批
          </button>
        )}
        <span className="ps-spacer" />
        <Link to="/settings" className="ps-settings" title="设置">
          设置
        </Link>
      </header>

      <nav className="ps-brands" aria-label="品牌">
        <button type="button" className={!filters.brand ? 'active' : undefined} onClick={() => setFilters({ brand: '' })}>
          全部 <span>{library.data?.sets ?? ''}</span>
        </button>
        {brands.map((brand) => (
          <button
            type="button"
            key={brand.slug}
            className={filters.brand === brand.slug ? 'active' : undefined}
            onClick={() => setFilters({ brand: brand.slug })}
          >
            {brand.name} <span>{brand.sets}</span>
          </button>
        ))}
      </nav>

      <div className="ps-status muted">
        {list.total === null && !list.error && '加载中…'}
        {list.total !== null && (
          <>
            {filters.q || filters.brand ? `找到 ${list.total} 套` : `共 ${list.total} 套 · ${library.data?.images ?? 0} 张`}
            {library.data?.scan.last && (
              <button type="button" className="link" onClick={rescan} title="立即重新扫描派生目录">
                {library.data.scan.running ? '扫描中…' : '刷新索引'}
              </button>
            )}
          </>
        )}
        {Boolean(list.error) && <span className="warn">列表加载失败，稍后重试。</span>}
      </div>

      {library.data && !library.data.enabled && (
        <div className="card">
          <h2>写真库未挂载</h2>
          <p className="muted">fav 没有找到写真派生目录（PHOTOSETS_ROOT，默认 /app/photosets）。</p>
        </div>
      )}
      {library.data?.enabled && list.total === 0 && (
        <div className="card">
          <h2>{filters.q || filters.brand ? '没有匹配的写真' : '还没有写真'}</h2>
          <p className="muted">
            {filters.q || filters.brand ? '换个关键词试试。' : '派生文件生成后，扫描（每 2 分钟）会把它们加进来。'}
          </p>
        </div>
      )}

      <div ref={gridRef} className="ps-grid" style={{ height: rows * rowHeight }}>
        {cards}
      </div>
    </div>
  );
}
