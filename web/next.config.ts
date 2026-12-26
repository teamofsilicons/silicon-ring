import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { NextConfig } from 'next';

const root = process.cwd();
const { version } = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')) as { version: string };

// The site runs on Vercel and only serves pages: the browser calls Ring's backend directly. Addresses are read when a
// page is served (lib/addresses.ts), so none of them belongs here, where it would be fixed at build time.
const config: NextConfig = {
  turbopack: { root },
  poweredByHeader: false,
  reactStrictMode: true,
  agentRules: false,
  images: { unoptimized: true },
  env: { NEXT_PUBLIC_RING_VERSION: version },
  outputFileTracingIncludes: {
    '/docs': ['./generated/content/cli.md'],
    '/privacy': ['./content/privacy.md'],
    '/support': ['./content/support.md'],
  },
  // The Content-Security-Policy changes with every request, so proxy.ts sets it.
  async headers() {
    return [
      {
        source: '/:path*',
        headers: [
          { key: 'Strict-Transport-Security', value: 'max-age=31536000' },
          { key: 'X-Content-Type-Options', value: 'nosniff' },
          { key: 'Referrer-Policy', value: 'no-referrer' },
          { key: 'X-Frame-Options', value: 'DENY' },
          { key: 'Cross-Origin-Opener-Policy', value: 'same-origin' },
          { key: 'Permissions-Policy', value: 'microphone=(self), camera=(self), geolocation=(), payment=(), usb=(), autoplay=(self)' },
        ],
      },
    ];
  },
};

export default config;
