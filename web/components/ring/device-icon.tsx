import { Monitor, Smartphone, Terminal } from 'lucide-react';
import type { Device } from '@/lib/types';

export function DeviceIcon({ device }: { device: Pick<Device, 'platform'> }) {
  const props = { size: 18, strokeWidth: 1.6, 'aria-hidden': true } as const;
  if (device.platform === 'cli') return <Terminal {...props} />;
  if (device.platform === 'ios' || device.platform === 'android' || device.platform === 'ipados') return <Smartphone {...props} />;
  return <Monitor {...props} />;
}
