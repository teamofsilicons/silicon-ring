// Every address the web app uses that belongs to Team of Silicons, or to whoever runs their own copy. Nothing else in
// web/ spells one out, apart from help texts. `<app>.teamofsilicons.com` is an app's pages, which a person opens;
// `backend.<app>.teamofsilicons.com` is its server, which programs call.
//
// They are read from the site's environment when a page is served, never when it is built, so one build works for any
// company. The page carries them to the browser in <meta name="ring-addresses"> (app/layout.tsx).

export interface Addresses {
  /** Ring's server. The browser calls it directly, for the API, the realtime socket and the media of a call. */
  ringBackend: string;
  /** This site. */
  ring: string;
  /** Silicon Accounts' pages, until /v1/meta names them. */
  accounts: string;
}

export const ADDRESSES_META = 'ring-addresses';

const DEFAULTS: Addresses = {
  ringBackend: 'https://backend.ring.teamofsilicons.com',
  ring: 'https://ring.teamofsilicons.com',
  accounts: 'https://accounts.teamofsilicons.com',
};

// Where recordings and voicemails play from: presigned links to Ring's S3 bucket.
const DEFAULT_MEDIA_ORIGINS = 'https://silicon-ring-assets-smdjuu0paizr.s3.us-west-1.amazonaws.com https://silicon-ring-assets-smdjuu0paizr.s3.amazonaws.com';

const development = process.env.NODE_ENV === 'development';

function isThisComputer(host: string) {
  return host === 'localhost' || host.endsWith('.localhost') || /^127\.\d+\.\d+\.\d+$/.test(host) || host === '[::1]';
}

/** The origin of `value`. It must be https, or http to this computer, because sign-ins are sent there. */
function origin(name: string, value: string) {
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new Error(`${name} is not a web address.`);
  }
  const secure = url.protocol === 'https:' || url.protocol === 'wss:';
  const local = (url.protocol === 'http:' || url.protocol === 'ws:') && (development || isThisComputer(url.hostname));
  if (!secure && !local) throw new Error(`${name} must start with https://.`);
  return `${url.protocol}//${url.host}`;
}

function setting(name: string) {
  const value = process.env[name]?.trim();
  return value ? origin(name, value) : null;
}

function fromEnvironment(): Addresses {
  return {
    ringBackend: setting('SILICON_RING_BACKEND_URL') ?? (development ? 'http://localhost:8765' : DEFAULTS.ringBackend),
    ring: setting('SILICON_RING_URL') ?? (development ? 'http://localhost:1420' : DEFAULTS.ring),
    accounts: setting('SILICON_ACCOUNTS_URL') ?? DEFAULTS.accounts,
  };
}

let fromPage: Addresses | null = null;

export function addresses(): Addresses {
  if (typeof document === 'undefined') return fromEnvironment();
  if (!fromPage) {
    const content = document.querySelector<HTMLMetaElement>(`meta[name="${ADDRESSES_META}"]`)?.content;
    fromPage = content ? (JSON.parse(content) as Addresses) : DEFAULTS;
  }
  return fromPage;
}

/** The https and wss forms of an origin. */
function bothSchemes(value: string) {
  const { protocol, host } = new URL(value);
  const secure = protocol === 'https:' || protocol === 'wss:';
  return secure ? [`https://${host}`, `wss://${host}`] : [`http://${host}`, `ws://${host}`];
}

export const socketOrigin = (value: string) => bothSchemes(value)[1];

/** What a page may load and call (Content-Security-Policy). Only on the server. */
export function contentSecurityPolicy(nonce: string) {
  const { ringBackend } = addresses();
  const livekit = setting('RING_LIVEKIT_PUBLIC_URL');
  const connect = new Set([...bothSchemes(ringBackend), ...(livekit ? bothSchemes(livekit) : [])]);
  const media = (process.env.RING_MEDIA_ORIGINS?.trim() || DEFAULT_MEDIA_ORIGINS).split(/\s+/).map(value => origin('RING_MEDIA_ORIGINS', value));
  return [
    "default-src 'self'",
    // 'strict-dynamic' lets Next's own scripts, which carry the nonce, load the rest of the bundle.
    `script-src 'self' 'nonce-${nonce}' 'strict-dynamic'${development ? " 'unsafe-eval'" : ''}`,
    "style-src 'self' 'unsafe-inline'",
    "img-src 'self' data: blob: https:",
    `media-src 'self' blob: ${media.join(' ')}`,
    "font-src 'self' data:",
    `connect-src 'self' ${[...connect].join(' ')}${development ? ' ws:' : ''}`,
    "worker-src 'self' blob:",
    "manifest-src 'self'",
    "frame-src 'none'",
    "frame-ancestors 'none'",
    "object-src 'none'",
    "base-uri 'self'",
    "form-action 'self'",
    ...(ringBackend.startsWith('https:') ? ['upgrade-insecure-requests'] : []),
  ].join('; ');
}
