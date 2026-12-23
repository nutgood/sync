import type { Bridge } from "./bridge";
export interface Session {
  bridge: Bridge;
  username: string;
  provider?: string;
  emailUnverified?: boolean;
  account: string;
  home: string;
  viewer: boolean;
  join: string | null;
}
