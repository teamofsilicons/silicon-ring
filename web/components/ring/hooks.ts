'use client';

import { useCallback, useEffect, useMemo, useState } from 'react';
import { SILICON_VIDEO, api, errorMessage } from '@/lib/api';
import { incomingRings, offeredAway, offeredHere } from '@/lib/store';
import type { Account } from '@/lib/types';
import { useRing } from './ring-context';

/** The server's current time (this browser's clock corrected by the realtime socket), refreshed every `intervalMs`. */
export function useNow(intervalMs = 1000) {
  const offset = useRing(state => state.clockOffset);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(timer);
  }, [intervalMs]);
  return now + offset;
}

export function useIncomingRings() {
  const calls = useRing(state => state.calls);
  const me = useRing(state => state.me);
  const dismissed = useRing(state => state.dismissed);
  const now = useRing(state => state.now);
  return useMemo(() => incomingRings({ calls, me, dismissed, now }), [calls, me, dismissed, now]);
}

/** The call another of my devices asks this browser to take, if any. */
export function useOfferedHere() {
  const calls = useRing(state => state.calls);
  const me = useRing(state => state.me);
  const offers = useRing(state => state.offers);
  const now = useRing(state => state.now);
  return useMemo(() => offeredHere({ calls, me, offers, now }), [calls, me, offers, now]);
}

/** The other device this call is offered to, while this browser waits for it to take the call. */
export function useOfferedAway(ringid: string) {
  return useRing(state => offeredAway(state, ringid));
}

/** Whether the server has a feature that came after the first v1 (`features` in /v1/meta). Older servers have none. */
export function useFeature(name: 'video' | 'handoff' | 'remove' | 'join' | 'screen_share' | typeof SILICON_VIDEO) {
  return useRing(state => state.meta?.features?.includes(name) ?? false);
}

/** Whether video can be offered with an account: with any carbon, and with a silicon when this server's silicons see. */
export function useVideoWith() {
  const video = useFeature('video');
  const siliconsSee = useFeature(SILICON_VIDEO);
  return (account: Account) => video && (account.kind === 'carbon' || siliconsSee);
}

export function useMe() {
  return useRing(state => state.me);
}

/** The call this browser is carrying audio for, if any. */
export function useMediaCall() {
  const media = useRing(state => state.media);
  const call = useRing(state => (state.media ? state.calls[state.media.ringid] : undefined));
  return { media, call };
}

/**
 * Names the tab for a screen that stands in for the route's own page (sign-in, loading), which would otherwise keep the
 * route's title, such as "Recents". The route's title comes back when the screen goes.
 */
export function useDocumentTitle(title: string) {
  useEffect(() => {
    const previous = document.title;
    document.title = title;
    return () => {
      if (document.title === title) document.title = previous;
    };
  }, [title]);
}

/** Tracks a CSS media query on the client. */
export function useMediaQuery(query: string) {
  const [matches, setMatches] = useState(false);
  useEffect(() => {
    const list = matchMedia(query);
    const update = () => setMatches(list.matches);
    update();
    list.addEventListener('change', update);
    return () => list.removeEventListener('change', update);
  }, [query]);
  return matches;
}

/** Keeps the screen from sleeping while `active`, where the browser can. */
export function useScreenAwake(active: boolean) {
  useEffect(() => {
    if (!active || !('wakeLock' in navigator)) return;
    let lock: WakeLockSentinel | null = null;
    let over = false;
    // The browser lets go of it whenever the page is hidden.
    const hold = () => {
      if (document.visibilityState !== 'visible') return;
      navigator.wakeLock.request('screen').then(
        held => {
          if (over) void held.release();
          else lock = held;
        },
        // Not allowed now (low battery, for one): the screen sleeps as usual.
        () => undefined,
      );
    };
    hold();
    document.addEventListener('visibilitychange', hold);
    return () => {
      over = true;
      document.removeEventListener('visibilitychange', hold);
      void lock?.release();
    };
  }, [active]);
}

/** This browser's cameras, by name. Browsers name them only once the site may use one, so read them while `active`. */
export function useCameras(active: boolean) {
  const [cameras, setCameras] = useState<{ deviceId: string; label: string }[]>([]);
  useEffect(() => {
    if (!active || !navigator.mediaDevices) return;
    let cancelled = false;
    const read = () => {
      navigator.mediaDevices.enumerateDevices().then(
        devices => {
          if (cancelled) return;
          setCameras(devices.filter(device => device.kind === 'videoinput' && device.deviceId).map((device, i) => ({ deviceId: device.deviceId, label: device.label || `Camera ${i + 1}` })));
        },
        () => undefined,
      );
    };
    read();
    navigator.mediaDevices.addEventListener('devicechange', read);
    return () => {
      cancelled = true;
      navigator.mediaDevices.removeEventListener('devicechange', read);
    };
  }, [active]);
  return cameras;
}

/**
 * The accounts you blocked (`GET /v1/blocks`), with block and unblock that keep the list current. Until the list loads,
 * or when it can't, it is empty and `loaded` is false.
 */
export function useBlocks() {
  const [blocked, setBlocked] = useState<Account[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    api.blocks().then(
      result => {
        if (cancelled) return;
        setBlocked(result.items);
        setLoaded(true);
        setError(null);
      },
      failure => { if (!cancelled) setError(errorMessage(failure)); },
    );
    return () => { cancelled = true; };
  }, []);

  const block = useCallback(async (account: Account) => {
    await api.block(account.uuid);
    setBlocked(current => (current.some(item => item.uuid === account.uuid) ? current : [account, ...current]));
  }, []);

  const unblock = useCallback(async (account: Account) => {
    await api.unblock(account.uuid);
    setBlocked(current => current.filter(item => item.uuid !== account.uuid));
  }, []);

  const isBlocked = useCallback((account: Pick<Account, 'uuid'>) => blocked.some(item => item.uuid === account.uuid), [blocked]);

  return { blocked, loaded, error, block, unblock, isBlocked };
}
