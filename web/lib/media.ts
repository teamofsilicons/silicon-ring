import {
  type AudioCaptureOptions, ConnectionState, createLocalAudioTrack, createLocalVideoTrack, DisconnectReason, type LocalAudioTrack,
  type LocalTrack, type LocalVideoTrack, type Participant, type RemoteTrack, Room, RoomEvent, type ScreenShareCaptureOptions, ScreenSharePresets, Track, type TrackPublication,
  type VideoCaptureOptions, VideoPresets,
} from 'livekit-client';
import { Preroll } from './preroll';
import type { MediaGrant } from './types';

export type MediaStatus = 'connecting' | 'connected' | 'reconnecting' | 'disconnected';

export interface EarlyMicrophone {
  track: LocalAudioTrack;
  preroll: Preroll | null;
}

/** How long an answered call waits for LiveKit to let the ready room in, before it joins the usual way. */
const UNLOCK_WAIT_MS = 700;

interface StandbyEntry {
  room: Room;
  identity: string;
  unlocked: Promise<boolean>;
  resolveUnlocked: (ok: boolean) => void;
  /** The room is not kept ready any more: it was let go, or it became the call. */
  over: () => void;
}

/** A camera that is on in the room, or a screen that somebody shares, whose picture has arrived here. */
export interface CameraFeed {
  /** Whose it is, as in a participant's media_identity. */
  identity: string;
  trackSid: string;
  /** It is their screen, which is shown whole. */
  screen: boolean;
  /** This browser's own camera: which one it is, and whether it faces away from the person. */
  own: { deviceId: string | null; facesAway: boolean } | null;
}

export interface MediaHandlers {
  onStatus: (status: MediaStatus) => void;
  onSpeakers: (identities: string[]) => void;
  onAudioBlocked: (blocked: boolean) => void;
  onMicrophoneError: (message: string | null) => void;
  /** Every camera showing now, this browser's own included. */
  onCameras: (cameras: CameraFeed[]) => void;
  /** This browser's camera could not start, or stopped by itself; it is off. */
  onCameraError: (message: string) => void;
  /** The room closed without this tab asking it to, in a way worth rejoining (network loss). */
  onLost: () => void;
  /** The server removed this participant, or another tab joined with the same identity: the audio is no longer here. */
  onRemoved: () => void;
}

function microphoneMessage(error: unknown) {
  const name = error instanceof DOMException ? error.name : '';
  if (name === 'NotAllowedError' || name === 'SecurityError') return 'Ring can’t use your microphone. Allow it in your browser’s site settings.';
  if (name === 'NotFoundError' || name === 'OverconstrainedError') return 'No microphone was found.';
  if (name === 'NotReadableError') return 'Your microphone is in use by another app.';
  return 'Your microphone could not be started.';
}

function cameraMessage(error: unknown) {
  const name = error instanceof DOMException ? error.name : '';
  if (name === 'NotAllowedError' || name === 'SecurityError') {
    return 'Ring can’t use your camera, so the call goes on without your video. Allow the camera in your browser’s site settings, then turn it on here.';
  }
  if (name === 'NotFoundError' || name === 'OverconstrainedError') return 'No camera was found.';
  if (name === 'NotReadableError' || name === 'AbortError') return 'Your camera is in use by another app. Close it there, then turn the camera on here.';
  return 'Your camera could not be started.';
}

/** Why a screen can't be shared; null when the person only chose nothing to share. */
function screenMessage(error: unknown) {
  const name = error instanceof DOMException ? error.name : '';
  // The same error for both, and only its text says which: this computer doesn't let the browser record the screen.
  if (name === 'NotAllowedError' && /system/i.test((error as DOMException).message)) {
    return 'This computer doesn’t let your browser record the screen. Allow it in the system’s privacy settings, then open the browser again.';
  }
  if (name === 'NotAllowedError' || name === 'AbortError') return null;
  return 'Your screen could not be shared.';
}

/** Phones' browsers can't share a screen. */
export const canShareScreen = () => typeof navigator !== 'undefined' && Boolean(navigator.mediaDevices?.getDisplayMedia);

/** Phones and tablets: they have a front and a back camera, and stop the camera of a page that is put away. */
export function isHandheld() {
  const agent = navigator.userAgent;
  // iPadOS asks for desktop sites with a Mac user agent; only the touch points give it away.
  return /Android|iPhone|iPad|iPod/i.test(agent) || (/Macintosh/i.test(agent) && navigator.maxTouchPoints > 1);
}

// Mono speech at 48 kHz through the browser's echo cancellation, noise suppression and gain control. Voice isolation
// (LiveKit turns it on by default) replaces noise suppression with a much stronger filter where the browser has one;
// it stays off so quiet syllables reach the transcript and the representative.
const CAPTURE: AudioCaptureOptions = {
  echoCancellation: true, noiseSuppression: true, autoGainControl: true, voiceIsolation: false, channelCount: 1, sampleRate: 48_000,
};

// At most 1280×720 at 30 frames a second. A phone held upright sends it upright.
const CAMERA: VideoCaptureOptions = { resolution: VideoPresets.h720.resolution, facingMode: 'user' };

// Sharp text matters more than smooth movement. Never the screen's sound, which the server refuses. This tab is left out
// of the choice: it would show itself in itself.
const SCREEN: ScreenShareCaptureOptions = {
  audio: false, contentHint: 'detail', resolution: ScreenSharePresets.h1080fps15.resolution, selfBrowserSurface: 'exclude', surfaceSwitching: 'include',
};

/**
 * The LiveKit side of one call on this browser: join with the server's media grant, publish exactly one microphone
 * track and at most one picture (the camera or the screen), play every remote audio track, and report who is speaking and whose camera is on
 * by LiveKit identity (matched to participants' media_identity by the caller).
 */
export class CallMedia {
  private room: Room | null = null;
  private leaving = false;
  private muted = false;
  /** Whether the person wants their camera on. */
  private camera = false;
  /** The camera being turned on or off, one change at a time. */
  private switching: Promise<void> | null = null;
  private cameras: CameraFeed[] = [];
  private preroll: Preroll | null = null;
  private readonly standby = new Map<string, StandbyEntry>();
  /** Counts up whenever the call here is over, so that a room that gets ready late does not open the microphone. */
  private turn = 0;
  private readonly sink: HTMLDivElement;

  constructor(private readonly handlers: MediaHandlers) {
    this.sink = document.createElement('div');
    this.sink.hidden = true;
    this.sink.dataset.ringAudio = '';
    document.body.appendChild(this.sink);
    // A phone put away pauses the camera, and the call goes on with sound; it comes back with the page. In a hidden tab
    // on a computer the camera stays on.
    if (isHandheld()) document.addEventListener('visibilitychange', this.applyCamera);
  }

  get identity() {
    return this.room?.localParticipant.identity ?? null;
  }

  hasStandby(ringid: string) {
    return this.standby.has(ringid);
  }

  /**
   * Pre-connects to LiveKit while a call rings, hidden and unable to hear or speak until accepted. Resolves once the
   * room is not kept ready any more.
   */
  prepareStandby(ringid: string, grant: MediaGrant): Promise<void> {
    this.dropStandby(ringid);

    const room = this.createRoom();
    let resolveUnlocked: (ok: boolean) => void = () => undefined;
    const unlocked = new Promise<boolean>(resolve => {
      resolveUnlocked = resolve;
    });
    let over: () => void = () => undefined;
    const kept = new Promise<void>(resolve => {
      over = resolve;
    });
    const entry: StandbyEntry = {
      over,
      room,
      identity: grant.identity,
      unlocked,
      resolveUnlocked,
    };
    room
      .on(RoomEvent.ParticipantPermissionsChanged, (_prev, participant: Participant) => {
        if (participant.isLocal && participant.permissions?.canPublish) resolveUnlocked(true);
      })
      .on(RoomEvent.Disconnected, () => {
        resolveUnlocked(false);
        if (this.standby.get(ringid) === entry) this.takeStandby(ringid);
      });
    // Nothing is attached to `this.sink` until `activateStandby` promotes this room after `accept`.
    room
      .connect(grant.url, grant.token, { autoSubscribe: true })
      .then(() => {
        if (room.localParticipant.permissions?.canPublish) resolveUnlocked(true);
      })
      .catch(() => {
        resolveUnlocked(false);
        if (this.standby.get(ringid) === entry) this.takeStandby(ringid);
      });
    this.standby.set(ringid, entry);
    return kept;
  }

  private takeStandby(ringid: string) {
    const entry = this.standby.get(ringid);
    this.standby.delete(ringid);
    entry?.over();
    return entry;
  }

  /** Must run inside the Answer click gesture so audio playback is unblocked on the standby room. */
  startStandbyAudio(ringid: string) {
    void this.standby.get(ringid)?.room.startAudio();
  }

  /** Starts capturing the microphone as soon as the person clicks Answer, in parallel with POST /accept. */
  primeMicrophone(): Promise<EarlyMicrophone | null> {
    return this.startMicrophone();
  }

  dropStandby(ringid: string) {
    const entry = this.takeStandby(ringid);
    if (!entry) return;
    entry.resolveUnlocked(false);
    void entry.room.disconnect(true);
  }

  dropAllStandby() {
    for (const ringid of Array.from(this.standby.keys())) this.dropStandby(ringid);
  }

  private createRoom() {
    return new Room({
      // Cameras arrive no larger than the tiles that show them, and nobody sends sizes that nobody watches.
      adaptiveStream: true,
      dynacast: true,
      disconnectOnPageLeave: true,
      audioCaptureDefaults: CAPTURE,
      videoCaptureDefaults: CAMERA,
      publishDefaults: {
        // Opus at 32 kbps (above LiveKit's 24 kbps speech preset) with RED, so a lost packet is rebuilt from the next one.
        // DTX stays off: it stops sending in pauses and clips the first syllable when speech resumes.
        audioPreset: { maxBitrate: 32_000 }, dtx: false, red: true,
        // Every Ring client decodes VP8.
        videoCodec: 'vp8', videoEncoding: VideoPresets.h720.encoding, simulcast: true, backupCodec: false,
      },
    });
  }

  private attachRoomHandlers(room: Room) {
    room
      .on(RoomEvent.TrackSubscribed, (track: RemoteTrack) => {
        if (this.room !== room) return;
        // A camera is attached by the tile that shows it (`showCamera`).
        if (track.kind === Track.Kind.Audio) this.sink.appendChild(track.attach());
        else this.updateCameras(room);
      })
      .on(RoomEvent.TrackUnsubscribed, (track: RemoteTrack) => {
        if (this.room !== room) return;
        if (track.kind === Track.Kind.Audio) for (const element of track.detach()) element.remove();
        else this.updateCameras(room);
      })
      .on(RoomEvent.TrackMuted, (publication: TrackPublication, participant: Participant) => {
        if (this.room !== room) return;
        this.updateCameras(room);
        // LiveKit mutes a camera that ended (unplugged, or its permission taken back) once it can't restart it.
        if (participant.isLocal && publication.source === Track.Source.Camera && this.wantsCamera() && !this.switching) {
          this.camera = false;
          this.handlers.onCameraError('Your camera stopped. Turn it on again to go on with video.');
        }
      })
      .on(RoomEvent.TrackUnmuted, () => this.updateCameras(room))
      .on(RoomEvent.LocalTrackPublished, () => this.updateCameras(room))
      .on(RoomEvent.LocalTrackUnpublished, () => this.updateCameras(room))
      .on(RoomEvent.ActiveSpeakersChanged, (speakers: Participant[]) => {
        if (this.room === room) this.handlers.onSpeakers(speakers.map(speaker => speaker.identity));
      })
      .on(RoomEvent.AudioPlaybackStatusChanged, () => {
        if (this.room === room) this.handlers.onAudioBlocked(!room.canPlaybackAudio);
      })
      .on(RoomEvent.Reconnecting, () => {
        if (this.room === room) this.handlers.onStatus('reconnecting');
      })
      .on(RoomEvent.Reconnected, () => {
        if (this.room === room) this.handlers.onStatus('connected');
      })
      .on(RoomEvent.Disconnected, (reason?: DisconnectReason) => {
        if (this.room !== room) return;
        this.room = null;
        this.handlers.onStatus('disconnected');
        this.handlers.onSpeakers([]);
        this.updateCameras(null);
        if (this.leaving || reason === DisconnectReason.CLIENT_INITIATED || reason === DisconnectReason.ROOM_DELETED) return;
        if (reason === DisconnectReason.PARTICIPANT_REMOVED || reason === DisconnectReason.DUPLICATE_IDENTITY) this.handlers.onRemoved();
        else this.handlers.onLost();
      });
  }

  /**
   * Promotes an already-connected standby room after `accept` unlocked its permissions, avoiding
   * a second WebRTC handshake. Falls back to a normal `connect` when the room was not ready in time.
   */
  async activateStandby(
    ringid: string,
    grant: MediaGrant,
    start: { muted: boolean; camera: boolean },
    earlyMic?: Promise<EarlyMicrophone | null>,
  ) {
    const entry = this.takeStandby(ringid);
    this.disconnect();
    // Set before waiting: a mute or a camera button pressed meanwhile counts.
    this.leaving = false;
    this.muted = start.muted;
    this.camera = start.camera;
    const turn = this.turn;

    // A room that is still being joined missed the unlocking, and will never be let in with its token.
    const unlocked = entry?.identity === grant.identity && entry.room.state === ConnectionState.Connected
      && (Boolean(entry.room.localParticipant.permissions?.canPublish)
        || (await Promise.race([entry.unlocked, new Promise<boolean>(resolve => setTimeout(() => resolve(false), UNLOCK_WAIT_MS))])));

    const over = this.turn !== turn;
    if (!entry || over || !unlocked || entry.room.state !== ConnectionState.Connected) {
      void entry?.room.disconnect(true);
      if (!over) await this.connect(grant, { muted: this.muted, camera: this.camera }, earlyMic);
      else if (earlyMic) this.cancelEarlyMicrophone(earlyMic);
      return;
    }

    const room = entry.room;
    this.room = room;
    this.attachRoomHandlers(room);
    for (const participant of room.remoteParticipants.values()) {
      for (const pub of participant.audioTrackPublications.values()) {
        if (pub.track) this.sink.appendChild(pub.track.attach());
      }
    }
    this.updateCameras(room);
    this.handlers.onStatus('connected');
    this.handlers.onAudioBlocked(!room.canPlaybackAudio);
    const starting = earlyMic ?? (!this.muted && grant.preroll_to ? this.startMicrophone() : Promise.resolve(null));
    await this.finishPublish(room, grant, starting);
  }

  async connect(grant: MediaGrant, start: { muted: boolean; camera: boolean }, earlyMic?: Promise<EarlyMicrophone | null>) {
    this.disconnect();
    this.leaving = false;
    const { muted } = start;
    this.muted = muted;
    this.camera = start.camera;
    const room = this.createRoom();
    this.room = room;
    this.attachRoomHandlers(room);

    this.handlers.onStatus('connecting');
    // The microphone starts while the room is joined rather than after: what it hears meanwhile (often the first words
    // after answering) is the pre-roll, which ring-media puts in front of the published track. Joining does not wait
    // for it, nor for a permission prompt.
    const starting = earlyMic ?? (!muted && grant.preroll_to ? this.startMicrophone() : Promise.resolve(null));
    try {
      await room.connect(grant.url, grant.token, { autoSubscribe: true });
    } catch (error) {
      void starting.then(early => this.stopMicrophone(early));
      throw error;
    }
    if (this.room !== room) {
      void starting.then(early => this.stopMicrophone(early));
      return;
    }
    this.handlers.onStatus('connected');
    this.handlers.onAudioBlocked(!room.canPlaybackAudio);
    await this.finishPublish(room, grant, starting);
  }

  private async finishPublish(room: Room, grant: MediaGrant, starting: Promise<EarlyMicrophone | null>) {
    const early = await starting;
    if (this.room !== room) {
      this.stopMicrophone(early);
      return;
    }
    this.preroll = early?.preroll ?? null;
    try {
      if (early && grant.preroll_to) {
        await early.preroll?.open(room, grant.preroll_to);
        if (this.muted) {
          early.preroll?.stop();
          await early.track.mute();
        }
        await room.localParticipant.publishTrack(early.track, { source: Track.Source.Microphone });
        early.preroll?.published(room);
      } else if (early) {
        early.preroll?.stop();
        if (this.muted) await early.track.mute();
        await room.localParticipant.publishTrack(early.track, { source: Track.Source.Microphone });
      } else {
        await room.localParticipant.setMicrophoneEnabled(!this.muted);
      }
      this.handlers.onMicrophoneError(null);
    } catch (error) {
      this.stopMicrophone(early);
      this.handlers.onMicrophoneError(microphoneMessage(error));
    }
    // After the microphone, so the voice never waits for the camera or its permission prompt.
    if (this.room === room) void this.applyCamera();
  }

  /** Stops an early microphone if `accept` failed before connecting. */
  cancelEarlyMicrophone(starting: Promise<EarlyMicrophone | null>) {
    void starting.then(early => this.stopMicrophone(early));
  }

  /** The microphone track, already listening for the pre-roll; null when it cannot start yet (the published
   * track then starts the usual way, and reports why it cannot). */
  private async startMicrophone() {
    const [track, preroll] = await Promise.all([createLocalAudioTrack(CAPTURE).catch(() => null), Preroll.prepare()]);
    if (!track) {
      preroll?.stop();
      return null;
    }
    preroll?.listen(track.mediaStreamTrack);
    return { track, preroll };
  }

  private stopMicrophone(early: { track: LocalAudioTrack; preroll: Preroll | null } | null) {
    early?.preroll?.stop();
    void early?.track.stop();
  }

  async setMuted(muted: boolean) {
    this.muted = muted;
    // Nothing more is heard once muted, pre-roll included.
    if (muted) this.preroll?.stop();
    const room = this.room;
    if (!room) return;
    try {
      await room.localParticipant.setMicrophoneEnabled(!muted);
      this.handlers.onMicrophoneError(null);
    } catch (error) {
      this.handlers.onMicrophoneError(microphoneMessage(error));
      throw error;
    }
  }

  // ------------------------------------------------------------------------------------------------ cameras

  /** Turns this browser's camera on or off. While the call is still connecting it follows once it has. */
  async setCamera(on: boolean) {
    this.camera = on;
    await this.applyCamera();
  }

  private wantsCamera() {
    return this.camera && !(isHandheld() && document.visibilityState === 'hidden');
  }

  /** Brings the published camera to what is wanted now. Changes asked for meanwhile are picked up before it ends. */
  private applyCamera = (): Promise<void> => {
    this.switching ??= this.bringCameraInLine().finally(() => {
      this.switching = null;
    });
    return this.switching;
  };

  private async bringCameraInLine() {
    for (;;) {
      const room = this.room;
      if (!room || room.state === ConnectionState.Connecting || room.state === ConnectionState.Disconnected) return;
      const on = this.wantsCamera();
      const { localParticipant } = room;
      if (localParticipant.isCameraEnabled === on) {
        this.updateCameras(room);
        return;
      }
      try {
        if (localParticipant.getTrackPublication(Track.Source.Camera)) await localParticipant.setCameraEnabled(on);
        else await this.publishCamera(room);
      } catch (error) {
        // Leaving the call while the camera starts is no error; the next room starts it again.
        if (this.room !== room) continue;
        this.camera = false;
        this.updateCameras(room);
        this.handlers.onCameraError(cameraMessage(error));
        return;
      }
    }
  }

  private async publishCamera(room: Room) {
    const track = await createLocalVideoTrack(CAMERA);
    // Turned off again, or the call left, while the permission prompt was up.
    if (this.room !== room || !this.wantsCamera()) {
      track.stop();
      return;
    }
    try {
      await room.localParticipant.publishTrack(track, { source: Track.Source.Camera });
    } catch (error) {
      track.stop();
      throw error;
    }
  }

  /** Changes to another of this browser's cameras, or with none named to the one on the other side of the phone. */
  async switchCamera(deviceId?: string) {
    const room = this.room;
    const track = room?.localParticipant.getTrackPublication(Track.Source.Camera)?.track as LocalVideoTrack | undefined;
    if (!room || !track || track.isMuted) return;
    const facesAway = track.mediaStreamTrack.getSettings().facingMode === 'environment';
    try {
      if (deviceId) await room.switchActiveDevice('videoinput', deviceId);
      else await track.restartTrack({ ...CAMERA, facingMode: facesAway ? 'user' : 'environment' });
      this.updateCameras(room);
    } catch (error) {
      if (this.room !== room) return;
      await this.setCamera(false);
      this.handlers.onCameraError(cameraMessage(error));
    }
  }

  /**
   * Lets the person choose a screen, a window or a tab, and returns what publishes it; null when they chose none. Must run
   * inside a user gesture. The camera has to be off before it is published: a person shows one picture. It ends with
   * `stopScreen`, or from the browser's own bar, after which LiveKit takes the track back.
   */
  async chooseScreen(): Promise<(() => Promise<void>) | null> {
    const room = this.room;
    if (room?.state !== ConnectionState.Connected) return null;
    let track: LocalTrack | undefined;
    try {
      [track] = await room.localParticipant.createScreenTracks(SCREEN);
    } catch (error) {
      const message = screenMessage(error);
      if (message) throw new Error(message);
    }
    if (!track) return null;
    return async () => {
      // The call was left, or the sharing stopped again, while the choice was open.
      if (this.room !== room || track.mediaStreamTrack.readyState === 'ended') {
        track.stop();
        return;
      }
      try {
        await room.localParticipant.publishTrack(track, {
          source: Track.Source.ScreenShare, screenShareEncoding: ScreenSharePresets.h1080fps15.encoding,
          // The smaller copy, for small tiles and for silicons, stays large enough to read.
          screenShareSimulcastLayers: [ScreenSharePresets.h720fps15],
        });
      } catch {
        track.stop();
        if (this.room === room) throw new Error('Your screen could not be shared.');
      }
    };
  }

  async stopScreen() {
    await this.room?.localParticipant.setScreenShareEnabled(false);
  }

  /** What someone shows: their screen while they share one, else their camera. */
  private shown(participant: Participant): TrackPublication | undefined {
    return [Track.Source.ScreenShare, Track.Source.Camera]
      .map(source => participant.getTrackPublication(source))
      .find(publication => publication?.track && !publication.isMuted);
  }

  /** Whose cameras are on, and who shares a screen: a publication that isn't muted. `null` when the room is gone. */
  private updateCameras(room: Room | null) {
    if (room && this.room !== room) return;
    const participants: Participant[] = room ? [room.localParticipant, ...room.remoteParticipants.values()] : [];
    const cameras = participants.flatMap((participant): CameraFeed[] => {
      const publication = this.shown(participant);
      if (!publication?.track) return [];
      const settings = participant.isLocal ? publication.track.mediaStreamTrack.getSettings() : null;
      return [{
        identity: participant.identity,
        trackSid: publication.trackSid,
        screen: publication.source === Track.Source.ScreenShare,
        own: settings ? { deviceId: settings.deviceId ?? null, facesAway: settings.facingMode === 'environment' } : null,
      }];
    });
    if (JSON.stringify(cameras) === JSON.stringify(this.cameras)) return;
    this.cameras = cameras;
    this.handlers.onCameras(cameras);
  }

  /** Plays someone's camera or screen in a video element, until the returned function is called. */
  showCamera(trackSid: string, element: HTMLVideoElement): () => void {
    const room = this.room;
    const participants: Participant[] = room ? [room.localParticipant, ...room.remoteParticipants.values()] : [];
    const track = participants.map(participant => participant.trackPublications.get(trackSid)).find(Boolean)?.track;
    track?.attach(element);
    return () => {
      track?.detach(element);
    };
  }

  /** Must run inside a user gesture when the browser blocked autoplay. */
  async startAudio() {
    await this.room?.startAudio();
    if (this.room) this.handlers.onAudioBlocked(!this.room.canPlaybackAudio);
  }

  disconnect() {
    this.turn += 1;
    this.preroll?.stop();
    this.preroll = null;
    const room = this.room;
    if (!room) return;
    this.leaving = true;
    this.room = null;
    this.camera = false;
    void room.disconnect(true);
    for (const element of Array.from(this.sink.children)) element.remove();
    this.handlers.onStatus('disconnected');
    this.handlers.onSpeakers([]);
    this.updateCameras(null);
  }

  dispose() {
    document.removeEventListener('visibilitychange', this.applyCamera);
    this.dropAllStandby();
    this.disconnect();
    this.sink.remove();
  }
}
