import { useEffect, useRef, useState } from 'react';
import { type PhotoFile, derivedUrl, formatBytes, originalUrl } from '../photosets/api';

/** The largest box of the file's aspect ratio that fits the area. */
function fit(file: PhotoFile, width: number, height: number): { width: number; height: number } {
  const w = file.w || 2;
  const h = file.h || 3;
  const scale = Math.min(width / w, height / h);
  return { width: Math.round(w * scale), height: Math.round(h * scale) };
}

function useWindowSize() {
  const [size, setSize] = useState(() => ({ width: window.innerWidth, height: window.innerHeight }));
  useEffect(() => {
    const update = () => setSize({ width: window.innerWidth, height: window.innerHeight });
    window.addEventListener('resize', update);
    return () => window.removeEventListener('resize', update);
  }, []);
  return size;
}

interface FileState {
  original: boolean;
  originalLoaded: boolean;
  zoom: boolean;
  previewLoaded: boolean;
  playOriginal: boolean;
}

const FRESH: FileState = { original: false, originalLoaded: false, zoom: false, previewLoaded: false, playOriginal: false };

const preloaded = new Set<string>();
function preload(url: string) {
  if (preloaded.has(url)) return;
  preloaded.add(url);
  const image = new Image();
  image.decoding = 'async';
  image.src = url;
}

/**
 * Full-screen viewer: the 640 px thumbnail at once (the grid already loaded it), the 2048 px
 * preview over it, and the original from 115 only when asked for (button or `O`).
 */
export function Viewer({
  rel,
  files,
  index,
  onIndex,
  onClose,
}: {
  rel: string;
  files: PhotoFile[];
  index: number;
  onIndex: (index: number) => void;
  onClose: () => void;
}) {
  const file = files[index];
  const size = useWindowSize();
  // What was asked of this one file. Kept with the file's key, so stepping to the next one
  // starts from nothing in the same render: no original fetched unasked, no stale preview.
  const key = `${rel}/${index}`;
  const [perFile, setPerFile] = useState<FileState & { key: string }>({ key, ...FRESH });
  const state = perFile.key === key ? perFile : { key, ...FRESH };
  const update = (change: Partial<FileState>) =>
    setPerFile((current) => ({ ...(current.key === key ? current : { key, ...FRESH }), ...change }));
  const { original, originalLoaded, zoom, previewLoaded, playOriginal } = state;
  const setOriginal = (value: boolean) => update({ original: value });
  const setZoom = (value: boolean | ((zoomed: boolean) => boolean)) =>
    update({ zoom: typeof value === 'function' ? value(zoom) : value });
  const [chrome, setChrome] = useState(true);
  const stageRef = useRef<HTMLDivElement>(null);

  // The neighbours' previews, so stepping through is instant.
  useEffect(() => {
    for (const offset of [1, 2, -1]) {
      const next = files[index + offset];
      if (next && !next.video) preload(derivedUrl(rel, 'p', next.f));
    }
  }, [files, index, rel]);

  const step = (delta: number) => {
    const next = index + delta;
    if (next >= 0 && next < files.length) onIndex(next);
  };

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onClose();
      else if (event.key === 'ArrowRight' || event.key === 'd' || event.key === ' ') {
        event.preventDefault();
        step(1);
      } else if (event.key === 'ArrowLeft' || event.key === 'a') step(-1);
      else if (event.key === 'o' || event.key === 'O') setOriginal(true);
      else if (event.key === 'Home') onIndex(0);
      else if (event.key === 'End') onIndex(files.length - 1);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  useEffect(() => {
    const previous = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    return () => {
      document.body.style.overflow = previous;
    };
  }, []);

  // Swipe left/right on touch screens; a tap toggles the buttons.
  const touch = useRef<{ x: number; y: number; t: number } | null>(null);
  const onPointerDown = (event: React.PointerEvent) => {
    if (event.pointerType === 'mouse') return;
    touch.current = { x: event.clientX, y: event.clientY, t: Date.now() };
  };
  const onPointerUp = (event: React.PointerEvent) => {
    const start = touch.current;
    touch.current = null;
    if (!start || zoom) return;
    const dx = event.clientX - start.x;
    const dy = event.clientY - start.y;
    if (Math.abs(dx) > 50 && Math.abs(dx) > Math.abs(dy) * 1.5) step(dx < 0 ? 1 : -1);
    else if (Math.abs(dy) > 90 && dy > 0) onClose();
    else if (Math.abs(dx) < 10 && Math.abs(dy) < 10 && Date.now() - start.t < 300) setChrome((shown) => !shown);
  };

  if (!file) return null;
  const box = fit(file, size.width, size.height);
  const thumb = derivedUrl(rel, 't', file.f);
  const preview = derivedUrl(rel, 'p', file.f);
  const source = originalUrl(rel, file.f);

  return (
    <div className={`ps-viewer${chrome ? '' : ' bare'}`} role="dialog" aria-modal="true">
      <div
        ref={stageRef}
        className={`ps-stage${zoom ? ' zoom' : ''}`}
        onPointerDown={onPointerDown}
        onPointerUp={onPointerUp}
        onClick={(event) => {
          if (event.target === event.currentTarget && !zoom) onClose();
        }}
      >
        {file.video ? (
          playOriginal ? (
            <video key="original" src={source} controls autoPlay playsInline style={{ maxWidth: '100%', maxHeight: '100%' }} />
          ) : (
            <video
              key="preview"
              src={derivedUrl(rel, 'v', file.f)}
              poster={thumb}
              muted
              autoPlay
              loop
              playsInline
              style={{ width: box.width, height: box.height }}
            />
          )
        ) : zoom && original ? (
          <img
            src={source}
            alt=""
            className="ps-zoomed"
            onClick={(event) => {
              const stage = stageRef.current;
              setZoom(false);
              if (stage) stage.scrollTo(0, 0);
              event.stopPropagation();
            }}
          />
        ) : (
          <div
            key={key}
            className="ps-frame"
            style={{ width: box.width, height: box.height }}
            onClick={(event) => {
              event.stopPropagation();
              if (original && originalLoaded) setZoom(true);
            }}
          >
            <img src={thumb} alt="" draggable={false} />
            <img
              src={preview}
              alt=""
              draggable={false}
              className={previewLoaded ? 'loaded' : undefined}
              onLoad={() => update({ previewLoaded: true })}
            />
            {original && (
              <img
                src={source}
                alt=""
                draggable={false}
                className={originalLoaded ? 'loaded' : undefined}
                onLoad={() => update({ originalLoaded: true })}
              />
            )}
          </div>
        )}
      </div>

      <div className="ps-viewer-bar">
        <span className="ps-counter">
          {index + 1} / {files.length}
        </span>
        <span className="ps-file mono" title={file.f}>
          {file.f}
          {file.w && file.h ? ` · ${file.w}×${file.h}` : ''}
          {file.bytes ? ` · ${formatBytes(file.bytes)}` : ''}
        </span>
        <span className="ps-spacer" />
        {file.video ? (
          !playOriginal && (
            <button type="button" onClick={() => update({ playOriginal: true })}>
              播放原视频
            </button>
          )
        ) : !original ? (
          <button type="button" onClick={() => setOriginal(true)} title="从 115 读取原图（O）">
            原图
          </button>
        ) : !originalLoaded ? (
          <span className="muted">原图加载中…</span>
        ) : (
          <button type="button" className="ghost" onClick={() => setZoom((zoomed) => !zoomed)}>
            {zoom ? '适应窗口' : '1:1'}
          </button>
        )}
        <a className="ps-download" href={source} download={file.f.split('/').pop()} title="下载原文件">
          下载
        </a>
        <button type="button" className="ghost" onClick={onClose} aria-label="关闭">
          ✕
        </button>
      </div>

      {index > 0 && (
        <button type="button" className="ps-arrow left" onClick={() => step(-1)} aria-label="上一张">
          ‹
        </button>
      )}
      {index < files.length - 1 && (
        <button type="button" className="ps-arrow right" onClick={() => step(1)} aria-label="下一张">
          ›
        </button>
      )}
    </div>
  );
}
