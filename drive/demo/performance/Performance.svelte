<script lang="ts">
  import {
    ArrowLeftRight,
    Layers,
    Images,
    Braces,
    HardDrive,
    Server,
    FileText,
    Radio,
    Activity,
    Database,
    Download,
    Moon,
    Sun,
  } from "@lucide/svelte";
  import mark from "../../src/art/mark.svg?inline";
  import { driveSource, sources, studies, type Source } from "./data";
  import { suites } from "./clients";
  import Choice from "./Choice.svelte";
  import Transfers from "./Transfers.svelte";
  import Spaces from "./Spaces.svelte";
  import { spaceStudies } from "./spaces";
  import Albums from "./Albums.svelte";
  import { studies as albumStudies } from "./albums";
  import Clients from "./Clients.svelte";
  import Destinations from "./Destinations.svelte";
  import Documents from "./Documents.svelte";
  import Realtime from "./Realtime.svelte";
  import Api from "./Api.svelte";
  import SmallWrites from "./SmallWrites.svelte";
  import Encrypted from "./Encrypted.svelte";
  import Burst from "./Burst.svelte";
  import Reconnect from "./Reconnect.svelte";
  import Recovery from "./Recovery.svelte";
  import Capacity from "./Capacity.svelte";
  import "./performance.css";

  const tabs = [
    { name: "Drive", icon: ArrowLeftRight, key: "drive" },
    { name: "Spaces", icon: Layers, key: "spaces" },
    { name: "Albums", icon: Images, key: "albums" },
    { name: "SDK", icon: Braces, key: "clients" },
    { name: "Storage", icon: HardDrive, key: "transfers" },
    { name: "Office", icon: FileText, key: "office" },
    { name: "Realtime", icon: Radio, key: "realtime" },
    { name: "API", icon: Activity, key: "api" },
    { name: "Hosting", icon: Server, key: "hosting" },
    { name: "Capacity", icon: Database, key: "capacity" },
  ];
  const apiStudies = [
    { key: "apis", label: "API count", title: "API throughput and latency", note: "PostgreSQL 19 with object storage · Clients alternate between instances" },
    { key: "store", label: "Storage", title: "API throughput and latency", note: "One API instance per storage setup · PG means PostgreSQL 19" },
    { key: "writes", label: "Small writes", title: "Small writes", note: "Drive and the browser SDK · PostgreSQL 19 · Five runs per case" },
    { key: "load", label: "Write load", title: "Concurrent writes", note: "96 independent accounts · PostgreSQL 19 · Three runs per route" },
  ];
  let apiStudy = $state("apis");
  const api = $derived(apiStudies.find(view => view.key === apiStudy)!);
  let selection = $state("drive");
  let hosting = $state("libraries");
  const active = $derived(studies.find((view) => view.key === hosting)!);
  let study = $state("browser");
  let albumStudy = $state("reader");
  let spaceStudy = $state("matrix");
  let dark = $state(matchMedia("(prefers-color-scheme: dark)").matches);
  let objects = $state(false);
  let upgrade = $state(true);
  let pendingLink: number;
  let nextWrite = 0;

  function showStudy(key: string) {
    if (selection === "api" && apiStudies.some(s => s.key === key)) apiStudy = key;
    if (selection === "spaces" && spaceStudies.some(s => s.key === key)) spaceStudy = key;
    if (selection === "albums" && albumStudies.some(s => s.key === key)) albumStudy = key;
    if (selection === "hosting" && studies.some(s => s.key === key)) hosting = key;
    if (selection === "clients" && suites.some(s => s.key === key)) study = key;
    if (selection === "drive" && ["upgrade", "earlier"].includes(key)) upgrade = key === "upgrade";
  }
  function navigate() {
    clearTimeout(pendingLink);
    const [tab, key] = (location.hash.slice(1) || document.documentElement.dataset.report || "drive").split("/");
    selection = tabs.find(t => t.key === tab)?.key ?? "drive";
    if (key) showStudy(key);
  }
  function chooseStudy(key: string) {
    showStudy(key);
    // Change charts immediately. WebKit limits history writes, so coalesce
    // rapid switches and never overwrite a subsequent navigation.
    clearTimeout(pendingLink);
    const from = location.href;
    const hash = "#" + selection + "/" + key;
    if (location.hash === hash) return;
    const update = () => {
      if (location.href !== from) return;
      history.replaceState(null, "", hash);
      nextWrite = performance.now() + 200;
    };
    const wait = nextWrite - performance.now();
    if (wait <= 0) update();
    else pendingLink = window.setTimeout(update, wait);
  }
  navigate();

  let selectionSize = $state(1000);
  let throughput = $state(false);
  let file: Source = $derived.by(() => {
    switch (selection) {
      case "albums":
        if (albumStudy === "sharing") return "reference-example";
        if (albumStudy === "sqlite") return "reference-reader";
        return albumStudy === "index" ? "reference-index" : "references";
      case "spaces":
        return spaceStudy === "matrix" ? "space-transfers" : spaceStudy === "zip" ? "space-zip" : "space-paired";
      case "clients":
        return study === "destinations" || study === "exports" || study === "servers" ? study : "clients";
      case "drive":
        return driveSource(selectionSize, upgrade);
      case "office":
        return "office-saves";
      case "realtime":
        return throughput ? "pushes" : "realtime";
      case "api":
        return apiStudy === "writes" ? "small-writes" : apiStudy === "load" ? "write-load" : "api";
      case "hosting":
        return active.key;
      case "capacity":
        return "capacity";
      default:
        return objects ? "object-transfers" : "transfers";
    }
  });

  const csv = (name: Source) => "data:text/csv;charset=utf-8," + encodeURIComponent(sources[name]);
</script>

<svelte:window
  onhashchange={() => {
    navigate();
    window.scrollTo(0, 0);
  }}
/>
<div class={["app", { dark }]}>
  <header class="mast">
    <div class="shell top">
      <div class="brand">
        <img alt="" src={mark} width="32" height="32" />Sync <span>Performance</span>
      </div>
      <nav aria-label="Reports">
        {#each tabs as tab}
          <a href={"#" + tab.key} aria-current={selection === tab.key ? "page" : undefined}>
            <tab.icon size={17} strokeWidth={1.9} />{tab.name}
          </a>
        {/each}
      </nav>
      <div class="utilities">
        <a
          class="export"
          href={csv(file)}
          download={"sync-" + file + ".csv"}
          aria-label={selection === "capacity" ? "Download PostgreSQL measurements as CSV" : "Download measurements as CSV"}
        >
          <Download size={17} />CSV
        </a>
        <button
          class="theme"
          aria-label={dark ? "Light theme" : "Dark theme"}
          onclick={() => (dark = !dark)}
        >
          {#if dark}<Sun size={19} />{:else}<Moon size={19} />{/if}
        </button>
      </div>
    </div>
  </header>

  <main class="shell">
    {#if selection === "drive"}
      <Transfers
        drive
        bind:upgrade={() => upgrade, value => chooseStudy(value ? "upgrade" : "earlier")}
        bind:mb={selectionSize}
      />
    {:else if selection === "spaces"}
      <Spaces study={spaceStudy} select={chooseStudy} />
    {:else if selection === "albums"}
      <Albums study={albumStudy} select={chooseStudy} />
    {:else if selection === "clients"}
      <header class="intro">
        <div>
          <h1>Sync clients</h1>
          <p>{suites.find(s => s.key === study)?.note}</p>
        </div>
        <Choice label="Client study" value={study} options={suites} select={chooseStudy} />
      </header>
      {#if study === "destinations"}
        <Destinations />
      {:else}
        <Clients scope={study} />
      {/if}
    {:else if selection === "transfers"}
      <Transfers bind:objects />
    {:else if selection === "office"}
      <Documents />
    {:else if selection === "realtime"}
      <Realtime bind:throughput />
    {:else if selection === "api"}
      <header class="intro">
        <div>
          <h1>{api.title}</h1>
          <p>{api.note}</p>
        </div>
        <Choice label="Comparison" value={apiStudy} options={apiStudies} select={chooseStudy} />
      </header>
      {#if apiStudy === "writes" || apiStudy === "load"}
        <SmallWrites load={apiStudy === "load"} />
      {:else}
        <Api cluster={apiStudy === "apis"} />
      {/if}
    {:else if selection === "hosting"}
      <header class="intro">
        <div>
          <h1>{active.title}</h1>
          <p>{active.note}</p>
        </div>
        <Choice
          label="Hosting benchmarks"
          value={hosting}
          options={studies}
          select={chooseStudy}
        />
      </header>
      {#if hosting === "libraries"}
        <Transfers native />
      {:else if hosting === "encrypted"}
        <Encrypted />
      {:else if hosting === "clusters"}
        <Api hosted />
      {:else if hosting === "bursts"}
        <Burst />
      {:else if hosting === "reconnects"}
        <Reconnect />
      {:else}
        <Recovery />
      {/if}
    {:else if selection === "capacity"}
      <Capacity />
      <a class="secondary" download="sync-capacity-chunks.csv" href={csv("capacity-chunks")}>
        <Download size={15} />Chunk samples
      </a>
      <a class="secondary" download="sync-capacity-foundationdb.csv" href={csv("capacity-foundationdb")}>
        <Download size={15} />FoundationDB measurements
      </a>
    {/if}
    <footer>Sync · December 2026 <span>Offline report</span></footer>
  </main>
</div>
