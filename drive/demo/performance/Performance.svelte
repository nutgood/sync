<script lang="ts">
  import {
    ArrowLeftRight,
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
  import { sources, studies, type Source } from "./data";
  import { suites } from "./clients";
  import Choice from "./Choice.svelte";
  import Transfers from "./Transfers.svelte";
  import Clients from "./Clients.svelte";
  import Destinations from "./Destinations.svelte";
  import Documents from "./Documents.svelte";
  import Realtime from "./Realtime.svelte";
  import Api from "./Api.svelte";
  import Encrypted from "./Encrypted.svelte";
  import Burst from "./Burst.svelte";
  import Reconnect from "./Reconnect.svelte";
  import Recovery from "./Recovery.svelte";
  import Capacity from "./Capacity.svelte";
  import "./performance.css";

  const tabs = [
    { name: "Drive", icon: ArrowLeftRight, key: "drive" },
    { name: "SDK", icon: Braces, key: "clients" },
    { name: "Storage", icon: HardDrive, key: "transfers" },
    { name: "Office", icon: FileText, key: "office" },
    { name: "Realtime", icon: Radio, key: "realtime" },
    { name: "API", icon: Activity, key: "api" },
    { name: "Hosting", icon: Server, key: "hosting" },
    { name: "Capacity", icon: Database, key: "capacity" },
  ];
  const tabName = () => tabs.find((t) => t.key === (location.hash.slice(1) || document.documentElement.dataset.report))?.key ?? "drive";
  let selection = $state(tabName());
  let hosting = $state("libraries");
  const active = $derived(studies.find((view) => view.key === hosting)!);
  let study = $state("browser");
  let dark = $state(matchMedia("(prefers-color-scheme: dark)").matches);
  let objects = $state(false);
  let selectionSize = $state(1000);
  let throughput = $state(false);
  let file: Source = $derived.by(() => {
    switch (selection) {
      case "clients":
        return study === "destinations" || study === "exports" || study === "servers" ? study : "clients";
      case "drive":
        return selectionSize ? "streaming" : "selections";
      case "office":
        return "office-saves";
      case "realtime":
        return throughput ? "pushes" : "realtime";
      case "api":
        return "api";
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
    selection = tabName();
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
      <Transfers drive bind:mb={selectionSize} />
    {:else if selection === "clients"}
      <header class="intro">
        <div>
          <h1>Sync clients</h1>
          <p>{suites.find(s => s.key === study)?.note}</p>
        </div>
        <Choice label="Client study" value={study} options={suites} select={key => (study = key)} />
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
      <Api />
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
          select={(key) => (hosting = key)}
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
