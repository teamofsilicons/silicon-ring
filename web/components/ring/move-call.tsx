'use client';

import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { Suspense, useEffect, useState } from 'react';
import { Alert } from '@teamofsilicons/silicon-ui/alert';
import { Button } from '@teamofsilicons/silicon-ui/button';
import { Dialog, DialogContent } from '@teamofsilicons/silicon-ui/dialog';
import { Skeleton } from '@teamofsilicons/silicon-ui/skeleton';
import { useToastStack } from '@teamofsilicons/silicon-ui/toast-stack';
import { ApiError, api, errorMessage } from '@/lib/api';
import { callNames, deviceLabel, myParticipant, otherPeople, peopleOnCall, when } from '@/lib/format';
import type { OfferedCall } from '@/lib/store';
import type { Call, Device } from '@/lib/types';
import { DeviceIcon } from './device-icon';
import { useMe, useOfferedAway, useOfferedHere } from './hooks';
import { PersonAvatar, Pixel } from './identity';
import { useRing, useRingStore } from './ring-context';
import styles from './move-call.module.css';

/** Move call: the account's other devices. The one chosen is asked to take the call. */
export function MoveCallDialog({ call, open, onClose }: { call: Call; open: boolean; onClose: () => void }) {
  return (
    <Dialog open={open} onOpenChange={next => { if (!next) onClose(); }}>
      {open ? (
        <DialogContent title="Move call" description="The call stays here until the other device takes it.">
          <DeviceList call={call} onDone={onClose} />
        </DialogContent>
      ) : null}
    </Dialog>
  );
}

function DeviceList({ call, onDone }: { call: Call; onDone: () => void }) {
  const store = useRingStore();
  const me = useMe();
  const revision = useRing(state => state.revision.devices);
  const { toast } = useToastStack();
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [asking, setAsking] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    api.devices().then(
      result => { if (!cancelled) { setDevices(result.items); setError(null); } },
      failure => { if (!cancelled) setError(errorMessage(failure)); },
    );
    return () => { cancelled = true; };
  }, [revision]);

  // Not this browser (the call screen has Switch to this browser), nor the device the call is on already.
  const carrying = myParticipant(call, me?.account.uuid)?.device?.device_id;
  const others = (devices ?? [])
    .filter(device => device.platform !== 'cli' && device.device_id !== me?.device.device_id && device.device_id !== carrying)
    .sort((a, b) => Number(b.online) - Number(a.online));

  async function ask(device: Device) {
    setAsking(device.device_id);
    try {
      await store.offerCall(call.ringid, device.device_id);
      onDone();
    } catch (failure) {
      if (failure instanceof ApiError && failure.code === 'device_offline') {
        toast({ type: 'error', title: `${deviceLabel(device)} isn’t connected to Ring`, description: 'Open the app there and try again.' });
      } else toast({ type: 'error', title: 'Couldn’t move the call', description: errorMessage(failure) });
      setAsking(null);
    }
  }

  if (error && !devices) return <Alert tone="danger" title="Your devices didn’t load">{error}</Alert>;
  if (!devices) return <Skeleton lines={3} label="Loading your devices" />;
  if (!others.length) return <p className={styles.empty}>You aren’t signed in to Ring anywhere else. Sign in on another device to move calls to it.</p>;
  return (
    <ul className={styles.devices}>
      {others.map(device => (
        <li key={device.device_id} className={styles.device}>
          <span className={styles.icon}><DeviceIcon device={device} /></span>
          <span className={styles.text}>
            <span className={styles.name}>{deviceLabel(device)}</span>
            <Pixel>{device.online ? 'Online' : device.last_seen_at ? `Seen ${when(device.last_seen_at)}` : 'Offline'}</Pixel>
          </span>
          <Button
            size="sm"
            variant="secondary"
            aria-label={`Move the call to ${deviceLabel(device)}`}
            loading={asking === device.device_id}
            disabled={Boolean(asking)}
            onClick={() => void ask(device)}
          >
            Move
          </Button>
        </li>
      ))}
    </ul>
  );
}

/** While another device is asked to take this call: who is asked, and Cancel. */
export function AskingBanner({ call, className }: { call: Call; className: string }) {
  const store = useRingStore();
  const offer = useOfferedAway(call.ringid);
  const { toast } = useToastStack();
  if (!offer) return null;
  return (
    <div className={className} role="status">
      <span>Asking {deviceLabel(offer.to)}…</span>
      <Button
        size="sm"
        variant="secondary"
        onClick={() => {
          store.withdrawOffer(call.ringid).catch(error => toast({ type: 'error', title: `Couldn’t take it back from ${deviceLabel(offer.to)}`, description: errorMessage(error) }));
        }}
      >
        Cancel
      </Button>
    </div>
  );
}

/** Over whatever screen is open: a call another of my devices asks this browser to take. */
export function OfferedCallLayer() {
  return (
    <Suspense fallback={null}>
      <OfferedCallGate />
    </Suspense>
  );
}

function OfferedCallGate() {
  const offered = useOfferedHere();
  const pathname = usePathname();
  const params = useSearchParams();
  // The recording notice, a dialog, can come first: Take call waits for it, and Not now there brings this back.
  const behindNotice = useRing(state => Boolean(state.recordingNotice));
  // A notification's Take call opens /call?action=take, which takes it itself.
  const handledByPage = pathname.startsWith('/call') && params.get('action') === 'take' && params.get('id') === offered?.offer.ringid;
  if (!offered || behindNotice || handledByPage) return null;
  return <OfferedCallCard key={offered.offer.ringid} offered={offered} />;
}

function OfferedCallCard({ offered: { call, offer } }: { offered: OfferedCall }) {
  const store = useRingStore();
  const me = useMe();
  const router = useRouter();
  const { toast } = useToastStack();
  const [taking, setTaking] = useState(false);
  const meUuid = me?.account.uuid;
  const person = peopleOnCall(call, meUuid)[0] ?? otherPeople(call, meUuid)[0];

  async function take() {
    setTaking(true);
    try {
      if (await store.switchHere(call.ringid)) router.push(`/call?id=${encodeURIComponent(call.ringid)}`);
    } catch (error) {
      toast({ type: 'error', title: 'Couldn’t take the call', description: errorMessage(error) });
    } finally {
      setTaking(false);
    }
  }

  return (
    <div className={styles.frame}>
      <section className={styles.card} aria-label="A call to continue here">
        {person ? <PersonAvatar account={person} size="md" /> : null}
        <div className={styles.text} role="alert">
          <span className={styles.question}>Continue your call with {callNames(call, meUuid)} here?</span>
          <Pixel>On {deviceLabel(offer.from)}</Pixel>
        </div>
        <span className={styles.actions}>
          {/* An offer that can't be turned down now still ends by itself within a minute. */}
          <Button size="sm" variant="ghost" disabled={taking} onClick={() => void store.withdrawOffer(call.ringid).catch(() => undefined)}>Not now</Button>
          <Button size="sm" variant="primary" loading={taking} onClick={() => void take()}>Take call</Button>
        </span>
      </section>
    </div>
  );
}
