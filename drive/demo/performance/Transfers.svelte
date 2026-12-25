<script lang="ts">
  import { ArrowDownToLine, ArrowUpFromLine, ChevronDown } from "@lucide/svelte";
  import {
    clock, driveSource, files, fileSize, fmt, median, network, profiles, size,
    transferSet, transferTables, values, type TransferSource,
  } from "./data";
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";

  let {
    drive = false, native = false, objects = $bindable(false),
    upgrade = $bindable(false), mb = $bindable(1000),
  } = $props();
  let selected = $state("");
  let compare = $state<"profile" | "size">();
  const group = $derived(drive && mb === 0);
  const source: TransferSource = $derived(
    native ? "libraries" : drive ? driveSource(mb, upgrade) : objects ? "object-transfers" : "transfers",
  );
  const samples = $derived(transferTables[source]);
  const links = $derived(Object.keys(profiles).filter((p) => samples.some((r) => r.profile === p)));
  const initial = $derived(upgrade ? "fiber" : native ? "remote" : drive ? "split-fiber" : "local");
  const profile = $derived(links.includes(selected) ? selected : initial);
  const split = $derived(upgrade || profile.startsWith("split-"));
  const byProfile = $derived(group || (compare ? compare === "profile" : drive || native));
  const label = $derived(group ? "24 files × 64 kB" : fileSize(mb));
  const choices = files.map((n) => ({ key: String(n), label: fileSize(n) }));
  const up = $derived(transferSet(source, profile, mb, "upload_ms"));
  const down = $derived(transferSet(source, profile, mb, "download_ms"));
  const visible = $derived(native ? null : transferSet(source, profile, mb, objects ? "visible_ms" : "local_ms"));
  const feedback = $derived(
    (drive && !group) || native ? transferSet(source, profile, mb, "feedback_ms") : null,
  );
  function rate(times: number[][]) {
    return fmt((mb * 8) / median(times[1])) + " Mbps";
  }
  const runs = $derived([
    ...(feedback ? [{ label: "First feedback", times: feedback }] : []),
    ...(visible ? [{ label: "Ready locally", times: visible }] : []),
    { label: "Upload", times: up },
    { label: "Download", times: down },
  ]);
  const sent = $derived(
    drive && !group ?
      median(values(samples, "sent_at_local_bytes", { profile, size_mb: mb, build: "after" })) : 0,
  );
  const dataset = $derived(
    objects
      ? "PostgreSQL 19 and S3"
      : upgrade || profile === "nfs"
        ? "PostgreSQL 19 and NFS"
        : "SQLite and local disk",
  );
  const comparisons = $derived(
    (byProfile ? links : files).map((id) => {
      const key = typeof id === "string" ? id : profile;
      const n = typeof id === "number" ? id : mb;
      const times = ["upload_ms", "download_ms"].map((field) => {
        const [before, after] = transferSet(source, key, n, field).map(median);
        const delta = 100 * (after / before - 1);
        return { after, change: Math.abs(delta) < 0.05 ? 0 : delta, speeds: [n / before, n / after] };
      });
      return {
        key,
        size: n,
        name: byProfile ? profiles[key] : fileSize(n),
        selected: profile === key && mb === n,
        times,
      };
    }),
  );
  const rateChart = $derived((drive || native) && !byProfile);
  // Keep both directions and all sizes on the same scale for a given link.
  const fastest = $derived(
    Math.max(...comparisons.flatMap((row) => row.times.flatMap((entry) => entry.speeds))),
  );
  function compareRow(key: string, size: number) {
    if (byProfile) selected = key;
    else mb = size;
  }
</script>

{#if !native}
<header class="intro">
  <div>
    <h1>{drive ? "Drive transfers" : "File transfers"}</h1>
    <p>
      {drive ? split ? "Signed images · Separate origins" : "Combined host · Local builds" : "Paired Chromium profiles"}
      · Three trials per build · {dataset}
    </p>
  </div>
  {#if drive}
    <Choice
      label="Selection"
      value={String(mb)}
      select={(v) => (mb = Number(v))}
      options={[...choices, { key: "0", label: "24 files" }]}
    />
  {:else}
    <Choice
      label="Benchmark"
      value={objects ? "s3" : "files"}
      select={(v) => {
        selected = profile;
        objects = v === "s3";
      }}
      options={[
        { label: "File storage", key: "files" },
        { label: "Object storage", key: "s3" },
      ]}
    />
  {/if}
</header>
{/if}
<div class="controls">
  <div class="network">
    <label class="select">
      <span class="sr-only">Network profile</span>
      <select value={profile} onchange={(event) => (selected = event.currentTarget.value)}>
        {#each links as name}<option value={name}>{profiles[name]}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </label>
    <span>{profile !== "local" && profile !== "nfs" ? "Simulated · " : ""}{network(source, profile)}</span>
  </div>
  {#if drive}
    <Choice
      label="Drive comparison"
      value={upgrade ? "upgrade" : "clients"}
      options={[
        { key: "upgrade", label: "Release upgrade" },
        { key: "clients", label: "Earlier clients" },
      ]}
      select={(key) => {
        const next = key === "upgrade";
        if (next !== upgrade) {
          // Keep the link speed when changing studies. Prefer the matching
          // two-origin sample if the earlier study measured both layouts.
          const link = profile.replace(/^split-/, "");
          selected = !next && (link === "fiber" || link === "remote") ? "split-" + link : link;
          upgrade = next;
        }
      }}
    />
  {:else}
    <Choice
      label="File size"
      value={String(mb)}
      select={(v) => (mb = Number(v))}
      options={choices}
    />
  {/if}
</div>
<div class="two" aria-live="polite">
  <Pair
    title={native ? "Upload to the library" : group ? "Upload all 24 files" : "Upload to the other browser"}
    values={up}
    format={clock}
    note={!visible ? rate(up) + " · First feedback in " + clock(median(feedback![1])) : feedback
      ? rate(up) + " · Name shown in " + clock(median(feedback[1])) + " · Ready locally in " + clock(median(visible[1]))
      : (group ? "All files ready locally in " : "Ready locally in ") + clock(median(visible[1])) + "."}
  />
  <Pair
    title={native ? "Download and save" : group ? "Download as ZIP" : "Cold download"}
    values={down}
    format={clock}
    tone="teal"
    note={group
      ? "Every archive was unpacked and checked."
      : (drive || native ? rate(down) + " · " : "") + "Includes saving. Every block was checked."}
  />
</div>
<div class={["panel series transfers", { byProfile }]}>
  <div class="section-head">
    <h2>
      {byProfile ? label + " · Change in time" : profiles[profile] + " · Effective speed"}
    </h2>
    {#if !group}
      <Choice
        label="Compare transfers by"
        value={byProfile ? "profile" : "size"}
        select={(v) => (compare = v === "profile" ? "profile" : "size")}
        options={[
          { key: "size", label: "File sizes" },
          { key: "profile", label: "Profiles" },
        ]}
      />
    {/if}
  </div>
  <table class={["comparison", { rateChart }]}>
    <thead>
      <tr>
        <th scope="col">{byProfile ? "Profile" : "File"}</th>
        {#if byProfile}<th scope="col" class="link-setting">Mbps up/down · RTT</th>{/if}
        <th scope="col"><span><ArrowUpFromLine size={14} /> Upload</span></th>
        <th scope="col">{byProfile ? "Change" : "MB/s"}</th>
        <th scope="col"><span><ArrowDownToLine size={14} /> Download</span></th>
        <th scope="col">{byProfile ? "Change" : "MB/s"}</th>
      </tr>
    </thead>
    <tbody>
      {#each comparisons as { key, size: rowSize, name, selected: current, times }}
        <tr class={{ selected: current }} aria-current={current ? "true" : undefined}>
          <th scope="row">
            <button
              type="button"
              aria-label={"Compare " + name}
              aria-pressed={current}
              onclick={() => compareRow(key, rowSize)}
            >{name}</button>
          </th>
          {#if byProfile}<td class="link-setting">{network(source, key, true)}</td>{/if}
          {#each times as { after, change, speeds }, direction}
            <td>{clock(after)}</td>
            {#if byProfile}
              <td class={{ increase: change < 0, decrease: change > 0 }}>
                {change > 0 ? "+" : ""}{fmt(change)}%
              </td>
            {:else if rateChart}
              <td class={["rate", { teal: direction === 1 }]}>
                {#each speeds as speed, i}
                  <div class={["speed", { prior: i === 0 }]}>
                    <div class="track" aria-hidden="true">
                      <div class="fill" style:width={100 * speed / fastest + "%"}></div>
                    </div>
                    <span><span class="sr-only">{i ? "After" : "Before"} </span><data value={speed}>{fmt(speed, 2)}</data></span>
                  </div>
                {/each}
              </td>
            {:else}
              <td>{fmt(speeds[1], 2)}</td>
            {/if}
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
  {#if rateChart}
    <p class="caption">
      The top bar shows the previous speed. The bottom bar shows the new speed.
      Both directions use the same scale, up to {fmt(fastest, 2)} MB/s.
    </p>
  {/if}
</div>

{#if upgrade}
  <p class="caption">The earlier release used Drive 9f555ee and Sync 3a3f641. Both services now use d5b6b36. Times are medians of three trials.</p>
{/if}
<details>
  <summary>Timing and individual runs</summary>
  <div class="method">
    <p>
      Each chart compares two builds on the same computer and has its own scale. The table shows
      elapsed times for the newer build on controlled links. Negative changes mean less time.
      One MB is one million bytes.
    </p>
    {#if native}
    <p>
      These are server-readable library files with managed history. Upload runs from selection
      through publication in Drive. Download runs through saving in Chromium. Large downloads
      stream to a browser-managed file. The test verified both copies against the original.
    </p>
    <p>
      Three trials per build used disk-backed browser profiles on one machine. A loopback relay
      shared the simulated bandwidth across requests in each direction. Some profiles ran
      concurrently. The tests exclude Internet routing, packet loss and TLS.
    </p>
    {:else}
    <p>
      Upload runs from file selection until the other browser lists {group ? "all files" : "the file"}.
      Download runs from the menu command through saving. Both include the work of encryption or
      decryption. The test checks every byte after timing.
    </p>
    {#if feedback}
      <p class="feedback">
        The median wait for the name to appear went from {clock(median(feedback[0]))} to
        {clock(median(feedback[1]))}. This measures the page update from the file input event.
        The file is ready to open after the local save. Drive had sent a median of {size(sent)}
        by then, including control traffic. Rates use the original file size and total elapsed time.
      </p>
    {:else if group}
      <p>
        One selection contained 24 different files of 64,000 bytes each. The timed download includes
        building one ZIP. The test matched all file names and contents.
      </p>
    {:else if objects}
      <p>
        The object storage tests compare 3a3f641 and c2666a4 on PostgreSQL 19 with a synchronous
        standby and RustFS on NVMe. File and object storage used different builds.
      </p>
    {:else}
      <p>
        The file storage tests compare 7bfbf49 and c3b9a2c. Local NFS uses PostgreSQL 19 and a
        RAM-backed NFS 4.1 export. The other profiles use SQLite and local disk.
      </p>
    {/if}
    {#if upgrade}
      <p>
        The two services ran on separate origins with PostgreSQL 19 and NFS 4.1. Each trial used a
        new installation and two Chromium profiles on disk. Home and Mobile runs overlapped on
        separate simulated links. The relay models bandwidth and delay on one host. Timings
        exclude Internet routing, packet loss and TLS.
      </p>
    {:else if drive}
      <p>
        Both clients (3a3f641 and 9f555ee) used fresh Chromium profiles on disk.
        <span class="topologies">
          Split rows use signed Drive images with a separate Sync origin. Other rows use locally
          built clients with a combined server.
        </span>
        Each setup kept its API fixed. A relay simulated bandwidth and delay on one host.
        Some trials overlapped. Timings exclude Internet routing and TLS.
      </p>
    {/if}
    {/if}
    <table>
      <thead>
        <tr>
          <th scope="col">Elapsed time</th>
          {#each [1, 2, 3] as n}<th scope="col">Run {n}</th>{/each}
        </tr>
      </thead>
      <tbody>
        {#each ["Before", "After"] as build, i}
          {#each runs as run}
            <tr>
              <th scope="row">{run.label} · {build}</th>
              {#each run.times[i] as sample}<td>{fmt(sample, 3)} s</td>{/each}
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
</details>
