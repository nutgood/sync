<script lang="ts">
  import { ChevronDown } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { clock, encryptedSamples, files, fileSize, fmt, median, network, profiles, values } from "./data";

  const hosts = [
    { key: "sqlite-files", label: "SQLite · Disk", name: "SQLite · Local files" },
    { key: "postgres-nfs", label: "PG · NFS", name: "PostgreSQL · NFS" },
    { key: "postgres-s3", label: "PG · S3", name: "PostgreSQL · S3" },
    { key: "foundationdb-s3", label: "FDB · S3", name: "FoundationDB · S3" },
  ];
  const links = ["local", "fiber", "remote"];
  const stages = ["feedback_ms", "local_ms", "upload_ms", "download_ms"] as const;
  const sizes = files.map((mb) => ({ label: fileSize(mb), key: String(mb) }));
  let mb = $state(1000);
  let profile = $state("remote");
  let metric = $state("time");
  const rows = $derived(hosts.map(({ key, label, name }) => {
    const runs = stages.map((field) => values(encryptedSamples, field, { backend: key, profile, size_mb: mb }));
    const times = runs.map(median);
    const marks = times.slice(2).map((ms) => metric === "time" ? ms / 1000 : mb * 1000 / ms);
    return { label, name, runs, times, marks };
  }));
  const max = $derived(Math.max(...rows.flatMap((r) => r.marks)));
</script>

<div class="controls">
  <div class="network">
    <label class="select">
      <span class="sr-only">Network profile</span>
      <select bind:value={profile}>
        {#each links as name}<option value={name}>{profiles[name]}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </label>
    <span>{profile === "local" ? "" : "Simulated · "}{network("encrypted", profile)}</span>
  </div>
  <Choice label="File size" value={String(mb)} options={sizes} select={(v) => mb = Number(v)} />
</div>
<div class="two encrypted" aria-live="polite">
  {#each ["Upload to a second device", "Download and save"] as title, i}
    <section class={["panel", { teal: i === 1 }]}>
      <div class="section-head"><h2>{title}</h2><span class="hint">{fileSize(mb)}</span></div>
      <div class="bars">
        {#each rows as row}
          <div class="bar-row">
            <span>{row.label}</span>
            <div class="track" aria-hidden="true">
              <div class="fill" style:width={100 * row.marks[i] / max + "%"}></div>
            </div>
            <b>{metric === "time" ? clock(row.marks[i]) : fmt(row.marks[i], 2) + " MB/s"}</b>
          </div>
        {/each}
      </div>
    </section>
  {/each}
</div>
<div class="controls chart-scale">
  <span class="hint">Median of three trials · Both charts use the same scale</span>
  <Choice label="Chart metric" value={metric} select={(v) => metric = v}
    options={[{label:"Elapsed time",key:"time"}, {label:"Effective speed",key:"speed"}]} />
</div>
<section class="panel series encrypted-times">
  <div class="section-head">
    <h2>What each device sees</h2>
    <span class="hint">Upload starts at selection · Save starts at the download action</span>
  </div>
  <table>
    <thead>
      <tr>
        <th scope="col">Storage</th><th scope="col">Feedback</th><th scope="col">Ready here</th>
        <th scope="col">On peer</th><th scope="col">Saved</th>
      </tr>
    </thead>
    <tbody>
      {#each rows as row}
        <tr>
          <th scope="row"><span class="long-name">{row.name}</span><span class="short-name">{row.label}</span></th>
          {#each row.times as ms}<td>{clock(ms / 1000)}</td>{/each}
        </tr>
      {/each}
    </tbody>
  </table>
</section>
<p class="caption">
  Two paired Chromium profiles, one API and one physical host. Every saved file was checked against
  its original. The network settings apply between the browsers and the API.
</p>
<details>
  <summary>Test setup and individual timings</summary>
  <div class="method">
    <p>
      The first response is the file card appearing after selection. A local file can open while
      its encrypted upload continues. The peer sees it after Sync publishes the file. Saving on
      the peer includes decryption and the disk write. Verification runs outside the timer.
    </p>
    <p>
      These runs used disk-backed profiles, local files or NFS 4.1, PostgreSQL 19,
      FoundationDB 7.4.8 and a local S3 service over TLS. Each trial started with a fresh account.
      The charts use decimal MB and include application overhead.
    </p>
    <table>
      <thead>
        <tr>
          <th scope="col">Trial · ms</th><th scope="col">Feedback</th><th scope="col">Local</th>
          <th scope="col">Peer</th><th scope="col">Save</th>
        </tr>
      </thead>
      <tbody>
        {#each rows as row}
          {#each [0, 1, 2] as trial}
            <tr>
              <th scope="row">{row.label} · {trial + 1}</th>
              {#each row.runs as run}<td>{run[trial]}</td>{/each}
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
</details>
