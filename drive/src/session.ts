import type { Bridge } from "./bridge";
export interface Session {
  bridge: Bridge;
  username: string;
  provider?: string;
  emailUnverified?: boolean;
  account: string;
  home: string;
  viewer: boolean;
  // Kept out of the address bar. Used on reload or to retry after a worker failure.
  link: string | null;
  join: string | null;
}
