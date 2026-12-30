import { onMount } from "svelte";
import { Search, normalize } from "./office/search.svelte";
import { transferTime } from "./transfers";
import { message, OfflineError } from "./bridge";
import { browse, type Location, type View, titles } from "./model";
import type { Session } from "./session";
import type { Library } from "./filesystem/types";
import { ROOT, type Folder, type Item, type Offline, type Space, type SpacePolicy, type StagedFile, type SyncStatus, type Usage } from "./types";

// Keeps the current page until the holder calls its argument or releases it.
export type Hold = (ask:(leave:()=>void)=>void)=>()=>void;

// One instance per unlocked session. URLs and history carry only a page index.
// All decrypted labels and the search term live in memory.
export class DriveState {
  loc = $state.raw<Location>({view:"drive",path:[]});
  query = $state("");
  drawer = $state(false);
  libraries = $state.raw<Library[]>([]);
  library = $derived(this.libraries.find(l=>l.id===this.loc.library?.id));
  spaces = $state.raw(new Map<string,Space>());
  storagePolicy = $state.raw<SpacePolicy>();
  plaintextOnly = $state(false);
  upgradePending = $state(false);
  // Keep an accepted top-level folder visible when a personal role
  // replaces the server grant. Child spaces still open via their parent.
  roots = $derived([...this.spaces.values()]
    .filter(s=>!s.parent && s.id!==this.session.home && (s.owned || (!s.fault && s.root?.kind==="folder")))
    .sort((a,b)=>Number(b.owned)-Number(a.owned)));
  get home() { return this.session.home; }
  entries = $state.raw<Item[]>();
  private workerStatus = $state.raw<SyncStatus | null>(null);
  // Only a request started after the offline event can prove that Sync
  // is reachable again. This also works on local networks where the OS
  // may report no internet access throughout the session.
  private disconnectedAt = $state<number>();
  status = $derived(this.workerStatus && this.disconnectedAt !== undefined
    ? {...this.workerStatus, online:false, realtime:false} : this.workerStatus);
  usage = $state.raw<Usage>();
  offline = $state.raw<Offline>();
  error = $state("");
  // A review is separate from unrelated operation and connection errors.
  // Show unresolved changes again after reload or when a new one is blocked.
  reviewed = $state(false);
  // A later successful sync can clear its own outage notice. User operations
  // and verification failures still need attention after reconnecting.
  syncWarning = $state("");
  reading = $state("");
  checking = $state(false);
  pairing = $state(false);
  invitation = $state(false);
  paused = $state(false);
  linkError = $state("");
  linkOffline = $state(false);
  staging = $state.raw<{count:number;file:string;adding?:StagedFile}>({count:0,file:""});
  progress = $state.raw({done:0,total:0});
  downloadProgress = $state.raw({done:0,total:0});
  private tick = $state(0);
  private pages: Location[] = [];
  private index = 0;
  private holder?: (leave:()=>void)=>void;
  private released?: ()=>void;
  readonly hold: Hold = ask => {
    this.holder = ask;
    return () => {
      if (this.holder !== ask) return;
      this.holder = undefined;
      this.released?.();
      this.released = undefined;
    };
  };

  readonly documents:Search;
  constructor(private readonly session: Session) {
    const {bridge,viewer,home} = session;
    this.documents=new Search(bridge,()=>viewer?"":this.query,()=>this.entries);
    if (session.join) this.loc = {view:"shared",path:[]};
    this.pages = [this.loc];

    // Refresh an idle folder as soon as the worker sees a change. During a
    // burst, let each listing finish and keep one trailing refresh. Restarting
    // a slow, paginated search on every event can starve it indefinitely.
    let listing = false;
    let dirty = false;
    let statusRevision = 0;
    let nextRefresh = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = () => {
      timer = undefined;
      nextRefresh = performance.now() + 250;
      this.changed();
    };
    const invalidate = () => {
      if (listing) { dirty = true; return; }
      if (timer !== undefined) return;
      const delay = nextRefresh - performance.now();
      if (delay > 0) timer = setTimeout(refresh, delay);
      else refresh();
    };

    const searchAll = $derived(!!this.query.trim() && !viewer);
    $effect(() => {
      void this.loc;
      void searchAll;
      this.entries = undefined;
      this.offline = undefined;
      this.reading = "";
    });
    $effect(() => {
      const loc = this.loc;
      const all = searchAll;
      void this.tick;
      // Navigation and explicit refreshes include all changes already seen.
      clearTimeout(timer);
      timer = undefined;
      listing = true;
      dirty = false;
      let cancelled = false;
      void (async () => {
        try {
          const before = statusRevision;
          const data = await bridge.call("spaces");
          if (cancelled) return;
          const map = new Map(data.spaces.map(s => [s.id,s]));
          this.spaces = map;
          this.storagePolicy = data.policy;
          this.plaintextOnly = data.plaintextOnly === true;
          this.upgradePending = data.upgradePending === true;
          if (before === statusRevision) this.workerStatus = data.status;
          if(loc.library)return;
          // An open tab can lose a grant without a file change. Leave the
          // folder and remove obsolete breadcrumbs, including on Back.
          if (!viewer && loc.path.some(part=>part.space!==home && !map.has(part.space))) {
            this.loc = this.pages[this.index] = {view:"shared",path:[]};
            this.query = "";
            return;
          }
          const offline = !viewer && loc.view === "offline" && !loc.path.length && !all
            ? await bridge.call("offline") : undefined;
          const entries = offline ? offline.items.flatMap(({entry, space}) => {
            if (!entry) return [];
            const homeRoot = space === home && entry.id === ROOT;
            return [{...entry, space, homeRoot, name:homeRoot ? titles.drive : entry.name}];
          }) : await browse(bridge,map,home,loc,viewer,all ? "*" : "");
          if (cancelled) return;
          this.offline = offline;
          this.entries = entries;
          this.reading = "";
        } catch (err) {
          if (!cancelled) { this.reading = message(err); this.entries = undefined; }
        } finally {
          if (!cancelled) {
            listing = false;
            if (dirty) invalidate();
          }
        }
      })();
      return () => { cancelled = true; };
    });
    onMount(() => {
      let disposed=false,discovery=0;
      // A local commit includes account totals for the exact log position.
      // Leave a fallback for other devices, staged uploads and older hosts.
      // A late receipt for one space cannot cancel a refresh for another.
      let usageTimer: ReturnType<typeof setTimeout> | undefined;
      let usageRevision=0;
      const pendingUsage=new Map<string,string>();
      const refreshUsage=()=>{
        if (viewer) return;
        const revision=++usageRevision;
        clearTimeout(usageTimer);
        usageTimer=setTimeout(()=>{
          void bridge.call("usage").then(result=>{
            if (disposed || revision!==usageRevision) return;
            this.usage=result;
            pendingUsage.clear();
          }).catch(()=>{});
        },450);
      };
      refreshUsage();
      const discover=()=>{
        if(viewer)return;
        const request=++discovery;
        void bridge.call("filesystemSpaces").then(spaces=>{
          if(disposed || request!==discovery)return;
          // Removing the open library would also remove its unsaved text.
          // The server still refuses to save it without a grant.
          const open=this.library;
          if(this.holder && open && !spaces.some(s=>s.id===open.id)){
            this.released=discover;
            return;
          }
          this.libraries=spaces;
          if(this.loc.library && !this.library)this.go("drive");
        }).catch(()=>{ /* Older and offline hosts still support local encrypted files. */ });
      };
      discover();
      const off = bridge.on(e => {
        switch (e.type) {
          case "usage":
            // A verified space update always precedes its matching totals.
            // Ignore old replies, including those overtaken by a refresh.
            // Two spaces have independent logs, so their replies cannot
            // tell us which account total is newer. Keep the one refresh.
            if (viewer || pendingUsage.size!==1 || pendingUsage.get(e.space)!==e.seq) break;
            pendingUsage.delete(e.space);
            this.usage=e.account;
            usageRevision++;
            clearTimeout(usageTimer);
            break;
          case "changed": case "invitations":
            if (e.type === "changed" && e.space && e.seq) {
              pendingUsage.set(e.space,e.seq);
              refreshUsage();
            }
            if (e.type === "invitations") this.invitation = true;
            invalidate();
            break;
          case "paused": case "reauth": this.paused = true; break;
          case "resumed":
            discover();
            refreshUsage();
            this.paused = false;
            this.error = "";
            void this.sync("background");
            break;
          case "status":
            // A policy update can pause a space without changing the file log.
            // Reload the affected listing and ignore any older in-flight status.
            statusRevision++;
            if (e.status.updateRequired.join() !== (this.workerStatus?.updateRequired.join() ?? "")) invalidate();
            this.workerStatus = e.status;
            if (!e.status.blocked) this.reviewed = false;
            if (e.status.online) this.syncWarning = "";
            break;
          case "writeBlocked": this.reviewed = false; break;
          case "alert": this.error = e.message; break;
          case "enrollment": this.pairing = true; break;
          case "staging": this.staging = e; break;
          case "progress": this.progress = e; break;
          case "downloadProgress": this.downloadProgress = e; break;
        }
      });
      history.replaceState({page:0},"","/");
      const back = (e: PopStateEvent) => {
        const page = e.state?.page ?? 0;
        if (this.holder) {
          // The browser has already moved. Return to the page on screen,
          // which arrives here again, and repeat the move once allowed.
          const distance = page-this.index;
          if (distance) {
            history.go(-distance);
            this.holder(() => history.go(distance));
          }
          return;
        }
        this.index = page;
        this.loc = this.pages[this.index] ?? this.pages[0];
        this.query = ""; this.drawer = false;
      };
      const visible = () => {
        // Stop polling after a denial. A retry must be deliberate.
        if (!this.linkError && document.visibilityState === "visible") {
          refreshUsage();
          void this.sync("background");
        }
      };
      // A browser may report no Internet while a local Sync server is
      // reachable. Try once after the network settles. Only a new response
      // can clear the offline indicator if no online event arrives.
      let networkCheck: ReturnType<typeof setTimeout> | undefined;
      const disconnect = () => {
        this.disconnectedAt = transferTime();
        clearTimeout(networkCheck);
        if (!viewer) networkCheck = setTimeout(() => {
          if (!disposed && this.disconnectedAt !== undefined && document.visibilityState === "visible")
            void this.sync("background");
        }, 2500);
      };
      const reconnect = () => {
        clearTimeout(networkCheck);
        this.disconnectedAt = undefined;
        discover();
        visible();
      };
      const unsubscribe = bridge.transfers.subscribe(traffic => {
        if (this.disconnectedAt !== undefined && traffic.lastConfirmedStart > this.disconnectedAt)
          this.disconnectedAt = undefined;
      });
      // Read-only link sessions don't receive account WebSocket events.
      const poll = viewer ? setInterval(visible,5_000) : undefined;
      addEventListener("popstate",back);
      addEventListener("offline",disconnect);
      addEventListener("online",reconnect);
      document.addEventListener("visibilitychange",visible);
      return () => {
        disposed=true;
        off();
        clearTimeout(timer);
        clearTimeout(usageTimer);
        clearTimeout(networkCheck);
        clearInterval(poll);
        removeEventListener("popstate",back);
        unsubscribe();
        removeEventListener("offline",disconnect);
        removeEventListener("online",reconnect);
        document.removeEventListener("visibilitychange",visible);
      };
    });
  }

  here = $derived.by(() => {
    const {viewer,home} = this.session;
    return this.loc.path.at(-1) ?? {space:home,node:ROOT,name:viewer ? this.spaces.get(home)?.root?.name || "Shared files" : titles.drive};
  });
  current = $derived(this.spaces.get(this.here.space));
  files = $derived.by(() => {
    const q = normalize(this.query.trim());
    return q ? this.entries?.filter(f => normalize(f.name).includes(q) || this.documents.matches(f)) : this.entries;
  });

  go(view: View, path: Folder[] = [], library?: Location["library"]) {
    const current = {view,path,library};
    this.pages.splice(++this.index,Infinity,current);
    history.pushState({page:this.index},"","/");
    this.loc = current;
    this.query = "";
    this.drawer = false;
  }
  changed() { this.tick++; }

  // A user can reopen a file before the next listing arrives. Only replace
  // the version we edited. Keep the row's current label, star and other flags.
  saved(before:Item,file:Item) {
    const entries=this.entries;
    if(!entries || !file.version || !before.version || file.space!==before.space ||
      file.id!==before.id || file.mount!==before.mount)return;
    const index=entries.findIndex(f=>f.space===before.space && f.id===before.id &&
      f.mount===before.mount && f.version===before.version && !f.deleted && !f.moved);
    if(index<0)return;
    const next=entries.slice();
    const {version,size,modified,media}=file;
    next[index]={...entries[index],version,size,modified,media};
    this.entries=next;
  }

  async sync(trigger: "manual" | "background" = "manual") {
    if (this.checking || this.paused) return;
    this.checking = true;
    try {
      const result = await this.session.bridge.call("sync");
      this.linkOffline = !!result?.offline;
      // A failed refresh may preserve an already visible preview. It must
      // never bring the preview back after the server has denied access.
      if (!this.linkOffline) {
        this.linkError = "";
        this.syncWarning = "";
      }
    } catch (err) {
      if (this.session.viewer) {
        this.linkOffline = false;
        this.linkError = message(err);
      } else if (!this.paused) {
        if (err instanceof OfflineError) {
          // Background checks already update the connection indicator.
          if (trigger === "manual") this.syncWarning = err.message;
        } else this.error = message(err);
      }
    } finally {
      // Retry local reads even if the network is down. A link that could not
      // refresh can still show the last verified listing.
      if (!this.session.viewer || (!this.linkOffline && !this.linkError)) this.changed();
      this.checking = false;
    }
  }
}
