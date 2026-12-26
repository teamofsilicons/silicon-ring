import { NextResponse, type NextRequest } from 'next/server';
import { contentSecurityPolicy } from '@/lib/addresses';

// Runs before every page and gives it a fresh nonce, so only this app's own scripts run.
export function proxy(request: NextRequest) {
  const nonce = Buffer.from(crypto.getRandomValues(new Uint8Array(16))).toString('base64');
  const policy = contentSecurityPolicy(nonce);
  const headers = new Headers(request.headers);
  headers.set('x-nonce', nonce);
  headers.set('Content-Security-Policy', policy); // Next puts the nonce it finds here on its own scripts
  const response = NextResponse.next({ request: { headers } });
  response.headers.set('Content-Security-Policy', policy);
  return response;
}

export const config = {
  // Everything but files that never run or call anything. The service worker (/sw.js) does, so it gets the policy too.
  matcher: ['/((?!_next/static/|_next/image|sounds/|icons/|icon\\.svg|docs/cli\\.md|install\\.sh|manifest\\.webmanifest).*)'],
};
