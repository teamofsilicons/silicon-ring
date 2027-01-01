'use client';

import { useEffect, useRef, useState, type PointerEvent } from 'react';
import { SwitchCamera } from 'lucide-react';
import { Button } from '@teamofsilicons/silicon-ui/button';
import { Popover, PopoverContent, PopoverTrigger } from '@teamofsilicons/silicon-ui/popover';
import { RadioGroup } from '@teamofsilicons/silicon-ui/radio-group';
import { label } from '@/lib/format';
import { isHandheld, type CameraFeed } from '@/lib/media';
import type { Participant } from '@/lib/types';
import { useCameras } from './hooks';
import { PersonAvatar, Pixel, RepresentativeStatus, SiliconBadge } from './identity';
import { useRingStore } from './ring-context';
import styles from './video.module.css';

/** A camera or a shared screen, playing. Your own front camera is mirrored, for you only; others see it as it is. */
function CameraVideo({ feed, name }: { feed: CameraFeed; name: string }) {
  const store = useRingStore();
  const element = useRef<HTMLVideoElement>(null);
  const [upright, setUpright] = useState(false);
  const { trackSid, own, screen } = feed;

  useEffect(() => {
    if (!element.current) return;
    return store.showCamera(trackSid, element.current);
  }, [store, trackSid]);

  return (
    <video
      ref={element}
      className={styles.video}
      data-upright={upright || undefined}
      data-screen={screen || undefined}
      data-mirrored={(own && !screen && !own.facesAway) || undefined}
      muted
      playsInline
      aria-label={own ? `Your ${screen ? 'screen' : 'camera'}` : `${name}’s ${screen ? 'screen' : 'camera'}`}
      // A phone that turns over changes the shape of its picture during the call.
      onResize={event => setUpright(event.currentTarget.videoHeight > event.currentTarget.videoWidth)}
    />
  );
}

function VideoTile({ participant, feed, speaking, solo }: { participant: Participant; feed: CameraFeed | undefined; speaking: boolean; solo: boolean }) {
  const { account } = participant;
  return (
    <li className={styles.tile} data-camera={feed ? '' : undefined} data-speaking={speaking || undefined}>
      {feed ? <CameraVideo key={feed.trackSid} feed={feed} name={label(account)} /> : (
        <span className={styles.face}>
          <PersonAvatar account={account} size={solo ? 'xl' : 'lg'} />
          <RepresentativeStatus participant={participant} />
        </span>
      )}
      <span className={styles.name}>
        <span className={styles.nameText}>{label(account)}</span>
        <SiliconBadge account={account} />
      </span>
    </li>
  );
}

/** Flips between a phone's front and back camera; elsewhere, chooses one when there are several. */
function CameraSwitch({ feed }: { feed: CameraFeed }) {
  const store = useRingStore();
  const cameras = useCameras(true);
  const [busy, setBusy] = useState(false);
  if (cameras.length < 2) return null;

  async function change(deviceId?: string) {
    setBusy(true);
    await store.switchCamera(deviceId);
    setBusy(false);
  }

  const icon = <SwitchCamera size={16} strokeWidth={1.75} aria-hidden="true" />;
  if (isHandheld()) {
    return <Button size="sm" variant="secondary" aria-label="Flip camera" loading={busy} onClick={() => void change()}>{icon}</Button>;
  }
  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button size="sm" variant="secondary" aria-label="Choose camera" loading={busy}>{icon}</Button>
      </PopoverTrigger>
      <PopoverContent align="end">
        <RadioGroup
          label="Camera"
          value={feed.own?.deviceId ?? ''}
          onValueChange={deviceId => void change(deviceId)}
          options={cameras.map(camera => ({ value: camera.deviceId, label: camera.label }))}
        />
      </PopoverContent>
    </Popover>
  );
}

/** Your own camera, or the screen you share, in a corner of the nearest positioned box. It can be dragged to another corner. */
export function SelfView({ feed }: { feed: CameraFeed }) {
  const area = useRef<HTMLDivElement>(null);
  const start = useRef<{ x: number; y: number } | null>(null);
  const [corner, setCorner] = useState({ left: false, bottom: false });
  const [moved, setMoved] = useState<{ x: number; y: number } | null>(null);

  function press(event: PointerEvent<HTMLDivElement>) {
    // The camera button inside keeps its own presses.
    if (event.button !== 0 || !(event.target instanceof HTMLVideoElement)) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    start.current = { x: event.clientX, y: event.clientY };
  }

  function drag(event: PointerEvent<HTMLDivElement>) {
    if (start.current) setMoved({ x: event.clientX - start.current.x, y: event.clientY - start.current.y });
  }

  function drop(event: PointerEvent<HTMLDivElement>) {
    const box = area.current?.getBoundingClientRect();
    if (start.current && moved && box) {
      const tile = event.currentTarget.getBoundingClientRect();
      setCorner({ left: tile.left + tile.width / 2 < box.left + box.width / 2, bottom: tile.top + tile.height / 2 > box.top + box.height / 2 });
    }
    start.current = null;
    setMoved(null);
  }

  return (
    <div ref={area} className={styles.selfArea}>
      <div
        className={styles.self}
        data-left={corner.left || undefined}
        data-bottom={corner.bottom || undefined}
        data-dragging={moved ? '' : undefined}
        style={moved ? { transform: `translate(${moved.x}px, ${moved.y}px)` } : undefined}
        onPointerDown={press}
        onPointerMove={drag}
        onPointerUp={drop}
        onPointerCancel={drop}
      >
        <CameraVideo key={feed.trackSid} feed={feed} name="You" />
        {feed.screen ? null : <span className={styles.selfSwitch}><CameraSwitch feed={feed} /></span>}
      </div>
    </div>
  );
}

/**
 * A call with any camera on: everyone else in tiles (whoever has no camera on as their avatar), and your own camera in
 * a corner. While somebody shares a screen it takes most of the room, with the others in a strip below.
 */
export function VideoStage({ others, cameras, speaking }: {
  others: Participant[];
  cameras: CameraFeed[];
  speaking: Set<string>;
}) {
  const own = cameras.find(feed => feed.own);
  const feedOf = (participant: Participant) => cameras.find(feed => !feed.own && feed.identity === participant.media_identity);
  const sharer = others.find(participant => feedOf(participant)?.screen);
  const people = sharer ? [sharer, ...others.filter(participant => participant !== sharer)] : others;
  return (
    <div className={styles.stage}>
      <ul className={styles.tiles} data-count={others.length > 4 ? 'many' : others.length} data-sharing={sharer && others.length > 1 ? '' : undefined} aria-label="On the call">
        {people.map(participant => (
          <VideoTile
            key={participant.account.uuid}
            participant={participant}
            feed={feedOf(participant)}
            speaking={Boolean(participant.media_identity && speaking.has(participant.media_identity))}
            solo={others.length === 1}
          />
        ))}
        {!others.length ? <li className={styles.tile}><Pixel>Waiting for others…</Pixel></li> : null}
      </ul>
      {own ? <SelfView feed={own} /> : null}
    </div>
  );
}
