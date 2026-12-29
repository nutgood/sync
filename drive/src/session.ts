import type { Bridge } from "./bridge";
export interface Session {
  bridge: Bridge;
  username: string;
  provider?: string;
  emailUnverified?: boolean;
  account: string;
  home: string;
  viewer: boolean;
  // Kept out of the address bar. Only a reload needs it again.
  link: string | null;
  join: string | null;
}
