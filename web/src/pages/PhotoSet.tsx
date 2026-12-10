import { useQuery } from '@tanstack/react-query';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Link, useLocation, useNavigate, useParams, useSearchParams } from 'react-router-dom';
import { Viewer } from '../components/PhotoViewer';
import { formatDateTime } from '../format';
import { GALLERY_URL_KEY } from './Gallery';
import {
  type PhotoFile,
  type PhotosetDetail,
  derivedUrl,
  fetchDetail,
  fetchLibrary,
  formatBytes,
  issueLabel,
  placeholder,
  setBases,
} from '../photosets/api';

const GAP = 6;

interface Tile {
  index: number;
  file: PhotoFile;
  width: number;
  height: number;
}

/** Rows of equal height that fill the width, each image at its own aspect ratio. */
function justify(files: PhotoFile[], width: number, target: number): Tile[][] {
  const rows: Tile[][] = [];
  let row: { index: number; file: PhotoFile; ratio: number }[] = [];
  let ratios = 0;
  const flush = (last: boolean) => {
    if (!row.length) return;
    const available = width - GAP * (row.length - 1);
    const height = last ? Math.min(target, available / ratios) : available / ratios;
    rows.push(
      row.map((entry) => ({
        index: entry.index,
        file: entry.file,
        width: Math.floor(entry.ratio * height),
        height: Math.floor(height),
      })),
    );
    row = [];
    ratios = 0;
  };
  files.forEach((file, index) => {
    const ratio = file.w && file.h ? Math.min(3, Math.max(0.33, file.w / file.h)) : 2 / 3;
    row.push({ index, file, ratio });
    ratios += ratio;
    if (ratios * target + GAP * (row.length - 1) >= width) flush(false);
  });
  flush(true);
  return rows;
}

function TileImage({ rel, tile, onOpen }: { rel: string; tile: Tile; onOpen: () => void }) {
  const [loaded, setLoaded] = useState(false);
  const [hover, setHover] = useState(false);
  const { file } = tile;
  const background = placeholder(file.thumbhash);
  return (
    <button
      type="button"
      className="ps-tile"
      style={{ width: tile.width, height: tile.height, backgroundImage: background ? `url("${background}")` : undefined }}
      onClick={onOpen}
      onMouseEnter={() => file.video && setHover(true)}
      onMouseLeave={() => setHover(false)}
      aria-label={file.f}
    >
      <img
        src={derivedUrl(rel, 't', file.f)}
        alt=""
        loading="lazy"
        decoding="async"
        draggable={false}
        className={loaded ? 'loaded' : undefined}
        onLoad={() => setLoaded(true)}
      />
      {file.video && hover && <video src={derivedUrl(rel, 'v', file.f)} muted autoPlay loop playsInline />}
      {file.video && <span className="ps-badge video">▶ {file.dur ? formatDuration(file.dur) : '视频'}</span>}
    </button>
  );
}

export function formatDuration(seconds: number): string {
  const whole = Math.round(seconds);
  const minutes = Math.floor(whole / 60);
  return `${minutes}:${String(whole % 60).padStart(2, '0')}`;
}

function Meta({ set }: { set: PhotosetDetail }) {
  const issue = issueLabel(set);
  return (
    <div className="ps-meta">
      <Link to={`/?brand=${encodeURIComponent(set.brand)}`}>{set.brand_name}</Link>
      {issue && <span>{issue}</span>}
      {set.date && <span>{set.date}</span>}
      {set.models.map((model) => (
        <Link key={model} to={`/?q=${encodeURIComponent(model)}`}>
          {model}
        </Link>
      ))}
      <span>
        {set.images} 张{set.videos > 0 && ` · ${set.videos} 个视频`}
      </span>
      <span>{formatBytes(set.bytes)}</span>
      {set.errors > 0 && <span className="warn">{set.errors} 个文件未能生成预览</span>}
    </div>
  );
}

export function PhotoSetPage() {
  const params = useParams();
  const id = Number(params.id);
  const navigate = useNavigate();
  const [search, setSearch] = useSearchParams();
  const location = useLocation();
  const library = useQuery({ queryKey: ['photoset-library'], queryFn: fetchLibrary, staleTime: 60_000 });
  useEffect(() => {
    if (library.data) setBases(library.data);
  }, [library.data]);
  const detail = useQuery({
    queryKey: ['photoset', id],
    queryFn: () => fetchDetail(id),
    enabled: Number.isFinite(id),
    staleTime: 5 * 60_000,
  });

  useLayoutEffect(() => {
    window.scrollTo(0, 0);
  }, [id]);

  const wrapRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(() => Math.min(window.innerWidth, 1880) - 32);
  useLayoutEffect(() => {
    const element = wrapRef.current;
    if (!element) return undefined;
    setWidth(element.clientWidth);
    const observer = new ResizeObserver(() => setWidth(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  }, [detail.data]);

  const set = detail.data;
  const target = width < 560 ? 170 : 300;
  const rows = useMemo(() => (set ? justify(set.files, width, target) : []), [set, width, target]);

  const viewerIndex = search.get('i');
  const open = (index: number) => {
    const next = new URLSearchParams(search);
    next.set('i', String(index));
    setSearch(next, { state: location.state });
  };
  const showIndex = (index: number) => {
    const next = new URLSearchParams(search);
    next.set('i', String(index));
    setSearch(next, { replace: true, state: location.state });
  };
  const close = () => {
    const state = window.history.state as { idx?: number } | null;
    if (state?.idx) navigate(-1);
    else {
      const next = new URLSearchParams(search);
      next.delete('i');
      setSearch(next, { replace: true, state: location.state });
    }
  };

  // Keyboard: [ and ] step between sets of the brand when the viewer is closed.
  useEffect(() => {
    if (!set || viewerIndex !== null) return undefined;
    const onKey = (event: KeyboardEvent) => {
      if (event.target instanceof HTMLInputElement) return;
      if (event.key === '[' && set.neighbours.prev) navigate(`/s/${set.neighbours.prev}`);
      if (event.key === ']' && set.neighbours.next) navigate(`/s/${set.neighbours.next}`);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [set, viewerIndex, navigate]);

  // Straight back when the gallery opened this set (its list and scroll are kept);
  // otherwise (a link, [ and ]) to the gallery address last seen.
  const fromGallery = (location.state as { fromGallery?: boolean } | null)?.fromGallery;
  const back = () => {
    if (fromGallery) navigate(-1);
    else navigate(sessionStorage.getItem(GALLERY_URL_KEY) || '/');
  };

  return (
    <div className="gallery">
      <header className="ps-top">
        <button type="button" className="ghost" onClick={back}>
          ← 写真
        </button>
        <span className="ps-spacer" />
        {set?.neighbours.prev && (
          <Link className="ps-nav" to={`/s/${set.neighbours.prev}`} title="上一期（[）">
            ‹ 上一期
          </Link>
        )}
        {set?.neighbours.next && (
          <Link className="ps-nav" to={`/s/${set.neighbours.next}`} title="下一期（]）">
            下一期 ›
          </Link>
        )}
      </header>

      {detail.isLoading && <p className="muted">加载中…</p>}
      {detail.error && <p className="warn">{(detail.error as Error).message}</p>}

      {set && (
        <>
          <h1 className="ps-title">{set.title}</h1>
          <Meta set={set} />
          <div ref={wrapRef} className="ps-justified">
            {rows.map((row) => (
              <div className="ps-row" key={row[0].index} style={{ height: row[0].height }}>
                {row.map((tile) => (
                  <TileImage key={tile.index} rel={set.rel} tile={tile} onOpen={() => open(tile.index)} />
                ))}
              </div>
            ))}
          </div>
          <footer className="ps-foot muted">
            {set.path_115 && <div className="mono">{set.path_115}</div>}
            {set.derived_at && <div>入库 {formatDateTime(set.derived_at)}</div>}
          </footer>
          {viewerIndex !== null && set.files.length > 0 && (
            <Viewer
              rel={set.rel}
              files={set.files}
              index={Math.min(set.files.length - 1, Math.max(0, Number(viewerIndex) || 0))}
              onIndex={showIndex}
              onClose={close}
            />
          )}
        </>
      )}
    </div>
  );
}
