import {
  Cloud,
  CloudDrizzle,
  CloudFog,
  CloudLightning,
  CloudMoon,
  CloudRain,
  CloudSnow,
  Moon,
  Sun,
} from 'lucide-react';
import type { FC } from 'react';

type IconProps = { className?: string };

/** Filled sun-behind-cloud, as in the reference (original drawing). */
const CloudSunFilled: FC<IconProps> = ({ className }) => (
  <svg className={className} viewBox="0 0 16 16" aria-hidden="true">
    <circle cx="10.6" cy="5.4" r="3.5" fill="#ffc83a" />
    <path d="M4.3 14.2h6.1a2.75 2.75 0 0 0 .2-5.5 3.5 3.5 0 0 0-6.7 1.2 2.15 2.15 0 0 0 .4 4.3z" fill="var(--weather-cloud)" />
  </svg>
);

const lucide =
  (Icon: typeof Sun): FC<IconProps> =>
  ({ className }) => <Icon className={className} strokeWidth={2.2} />;

const ICONS = {
  sun: lucide(Sun),
  moon: lucide(Moon),
  cloudSun: CloudSunFilled,
  cloudMoon: lucide(CloudMoon),
  cloud: lucide(Cloud),
  fog: lucide(CloudFog),
  drizzle: lucide(CloudDrizzle),
  rain: lucide(CloudRain),
  snow: lucide(CloudSnow),
  thunder: lucide(CloudLightning),
};

/** WMO weather code → icon (0 clear, 1–3 cloud, 45/48 fog, 51–67 rain, 71–77 snow, 80–82 showers, 95–99 thunder). */
export function weatherIcon(code: number, isDay: boolean): FC<IconProps> {
  if (code === 0) return isDay ? ICONS.sun : ICONS.moon;
  if (code <= 2) return isDay ? ICONS.cloudSun : ICONS.cloudMoon;
  if (code === 3) return ICONS.cloud;
  if (code === 45 || code === 48) return ICONS.fog;
  if (code >= 51 && code <= 57) return ICONS.drizzle;
  if ((code >= 61 && code <= 67) || (code >= 80 && code <= 82)) return ICONS.rain;
  if ((code >= 71 && code <= 77) || code === 85 || code === 86) return ICONS.snow;
  if (code >= 95) return ICONS.thunder;
  return ICONS.cloud;
}
