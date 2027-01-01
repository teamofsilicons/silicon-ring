'use client';

import { useRouter } from 'next/navigation';
import { useState } from 'react';
import { Phone } from 'lucide-react';
import { Button } from '@teamofsilicons/silicon-ui/button';
import { useToastStack } from '@teamofsilicons/silicon-ui/toast-stack';
import { errorMessage } from '@/lib/api';
import { callNames, canJoin } from '@/lib/format';
import type { Call } from '@/lib/types';
import { useFeature, useMe } from './hooks';
import { useRingStore } from './ring-context';

/** Whether to offer Join for a call that goes on without me. */
export function useCanJoin(call: Call) {
  const me = useMe();
  const join = useFeature('join');
  return join && canJoin(call, me?.account.uuid);
}

/** Comes onto a call that goes on without me, and opens it. Show it only when `useCanJoin`. */
export function JoinButton({ call, size }: { call: Call; size?: 'sm' }) {
  const me = useMe();
  const store = useRingStore();
  const router = useRouter();
  const { toast } = useToastStack();
  const [busy, setBusy] = useState(false);

  async function join() {
    setBusy(true);
    try {
      if (await store.join(call.ringid)) router.push(`/call?id=${encodeURIComponent(call.ringid)}`);
    } catch (error) {
      toast({ type: 'error', title: 'Couldn’t join the call', description: errorMessage(error) });
    } finally {
      setBusy(false);
    }
  }

  return (
    <Button variant="primary" size={size} loading={busy} aria-label={`Join the call with ${callNames(call, me?.account.uuid)}`} onClick={() => void join()}>
      <Phone size={16} strokeWidth={1.75} aria-hidden="true" />
      Join
    </Button>
  );
}
