import type { Bridge } from "./bridge";
export interface Session {
  bridge: Bridge;
  username: string;
  provider?: string;
  account: string;
  home: string;
  viewer: boolean;
  join: string | null;
}
