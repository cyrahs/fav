import { useEffect, useState } from 'react';
import { Link, NavLink, Navigate, Outlet, Route, Routes } from 'react-router-dom';
import { TOKEN_TTL_DAYS, clearToken, getToken, onUnauthorized, setToken, verifyToken } from './api/client';
import { Logo } from './components/Logo';
import { JobsPage } from './pages/Jobs';
import { GalleryPage } from './pages/Gallery';
import { LoginsPage } from './pages/Logins';
import { OverviewPage } from './pages/Overview';
import { PhotoSetPage } from './pages/PhotoSet';
import { RecordsPage } from './pages/Records';
import { SettingsPage } from './pages/Settings';

function LoginScreen({ onAuthenticated }: { onAuthenticated: () => void }) {
  const [token, setTokenValue] = useState('');
  const [error, setError] = useState('');
  const [checking, setChecking] = useState(false);

  const submit = async (event: React.FormEvent) => {
    event.preventDefault();
    setChecking(true);
    setError('');
    try {
      if (await verifyToken(token.trim())) {
        setToken(token.trim());
        onAuthenticated();
      } else {
        setError('令牌无效。');
      }
    } catch {
      setError('无法连接到 API。');
    } finally {
      setChecking(false);
    }
  };

  return (
    <div className="login">
      <form className="card" onSubmit={submit}>
        <h1 className="brand">
          <Logo size={22} />
          fav 管理
        </h1>
        <p className="muted">
          输入部署的 API_TOKEN。它保存在本浏览器中，{TOKEN_TTL_DAYS} 天内（持续使用则顺延）无需重复输入，点「退出」立即清除。
        </p>
        <input
          type="password"
          value={token}
          autoFocus
          placeholder="API_TOKEN"
          onChange={(event) => setTokenValue(event.target.value)}
        />
        {error && <p className="warn">{error}</p>}
        <button type="submit" disabled={!token.trim() || checking}>
          {checking ? '验证中…' : '登录'}
        </button>
      </form>
    </div>
  );
}

function SettingsLayout({ onLogout }: { onLogout: () => void }) {
  return (
    <div className="app">
      <header className="topbar">
        <Link to="/" className="brand" title="回到写真">
          <Logo />
          fav
        </Link>
        <nav>
          <NavLink to="/settings" end>
            概览
          </NavLink>
          <NavLink to="/settings/records">记录</NavLink>
          <NavLink to="/settings/jobs">任务</NavLink>
          <NavLink to="/settings/logins">登录态</NavLink>
          <NavLink to="/settings/config">配置</NavLink>
        </nav>
        <Link to="/" className="topbar-home">
          写真
        </Link>
        <button type="button" className="ghost" onClick={onLogout}>
          退出
        </button>
      </header>

      <main>
        <Outlet />
      </main>
    </div>
  );
}

export function App() {
  const [authenticated, setAuthenticated] = useState(() => Boolean(getToken()));

  useEffect(() => onUnauthorized(() => setAuthenticated(false)), []);

  if (!authenticated) {
    return <LoginScreen onAuthenticated={() => setAuthenticated(true)} />;
  }

  const logout = () => {
    clearToken();
    setAuthenticated(false);
  };

  return (
    <Routes>
      <Route path="/" element={<GalleryPage />} />
      <Route path="/s/:id" element={<PhotoSetPage />} />
      <Route path="/settings" element={<SettingsLayout onLogout={logout} />}>
        <Route index element={<OverviewPage />} />
        <Route path="records" element={<RecordsPage />} />
        <Route path="jobs" element={<JobsPage />} />
        <Route path="logins" element={<LoginsPage />} />
        <Route path="config" element={<SettingsPage />} />
      </Route>
      {/* The pages' addresses before the photo gallery took the home page. */}
      <Route path="/records" element={<Navigate to="/settings/records" replace />} />
      <Route path="/jobs" element={<Navigate to="/settings/jobs" replace />} />
      <Route path="/logins" element={<Navigate to="/settings/logins" replace />} />
      <Route path="*" element={<Navigate to="/" replace />} />
    </Routes>
  );
}
