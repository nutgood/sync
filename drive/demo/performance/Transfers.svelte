<script lang="ts">
  import { ArrowDownToLine, ArrowUpFromLine, ChevronDown } from "@lucide/svelte";
  import { profiles, files, fileSize, network, transferSet, median, clock, fmt } from "./data";
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";

  let { objects = $bindable(false) } = $props();
  let profile = $state("local");
  let mb = $state(1000);
  const links = $derived(
    Object.keys(profiles).filter((p) => !objects || ["local", "fiber", "remote"].includes(p)),
  );
  const up = $derived(transferSet(objects, profile, mb, "upload_ms"));
  const down = $derived(transferSet(objects, profile, mb, "download_ms"));
  const visible = $derived(transferSet(objects, profile, mb, objects ? "visible_ms" : "local_ms"));
  const dataset = $derived(
    objects
      ? "PostgreSQL 19 and S3"
      : profile === "nfs"
        ? "PostgreSQL 19 and NFS"
        : "SQLite and local disk",
  );
  let byProfile = $state(false);
  const comparisons = $derived(
    (byProfile ? links : files).map((id) => {
      const key = typeof id === "string" ? id : profile;
      const n = typeof id === "number" ? id : mb;
      const times = ["upload_ms", "download_ms"].map((field) => {
        const [before, after] = transferSet(objects, key, n, field).map(median);
        return { after, change: 100 * (after / before - 1), speed: n / after };
      });
      return {
        key,
        name: byProfile ? profiles[key] : fileSize(n),
        selected: profile === key && mb === n,
        times,
      };
    }),
  );
  function choose(id: string) {
    if (id === "s3" && !["local", "fiber", "remote"].includes(profile)) profile = "local";
    objects = id === "s3";
  }
</script>

<header class="intro">
  <div>
    <h1>File transfers</h1>
    <p>Two paired Chromium browsers · Three trials per build · {dataset}</p>
  </div>
  <Choice
    label="Benchmark"
    value={objects ? "s3" : "files"}
    select={choose}
    options={[
      { label: "File storage", key: "files" },
      { label: "Object storage", key: "s3" },
    ]}
  />
</header>
<div class="controls">
  <div class="network">
    <label class="select">
      <span class="sr-only">Network profile</span>
      <select bind:value={profile}>
        {#each links as name}<option value={name}>{profiles[name]}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </label>
    <span>{network(objects, profile)}</span>
  </div>
  <Choice
    label="File size"
    value={String(mb)}
    select={(v) => (mb = Number(v))}
    options={files.map((n) => ({ key: String(n), label: fileSize(n) }))}
  />
</div>
<div class="two" aria-live="polite">
  <Pair
    title="Upload time"
    values={up}
    format={clock}
    note={"Includes " + clock(median(visible[1])) + " until the sender sees the file."}
  />
  <Pair
    title="Cold download time"
    values={down}
    format={clock}
    tone="teal"
    note={"Measured until the other browser finishes saving."}
  />
</div>
<div class={["panel series transfers", { byProfile }]}>
  <div class="section-head">
    <h2>
      {byProfile ? fileSize(mb) + " · Change in time" : profiles[profile] + " · Effective speed"}
    </h2>
    <Choice
      label="Compare transfers by"
      value={byProfile ? "profile" : "size"}
      select={(v) => (byProfile = v === "profile")}
      options={[
        { key: "size", label: "File sizes" },
        { key: "profile", label: "Profiles" },
      ]}
    />
  </div>
  <table class="comparison">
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
      {#each comparisons as { key, name, selected, times }}
        <tr class={{ selected }} aria-current={selected ? "true" : undefined}>
          <th scope="row">{name}</th>
          {#if byProfile}<td class="link-setting">{network(objects, key, true)}</td>{/if}
          {#each times as { after, change, speed }}
            <td>{clock(after)}</td>
            {#if byProfile}
              <td class={{ increase: change < 0, decrease: change > 0 }}>
                {change > 0 ? "+" : ""}{fmt(change)}%
              </td>
            {:else}
              <td>{fmt(speed, 2)}</td>
            {/if}
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
</div>

<details>
  <summary>Timing and individual runs</summary>
  <div class="method">
    <p>
      The two charts have separate scales. Each median compares builds on the same storage setup and
      link. The profiles use controlled network conditions on one host. One MB is one million bytes.
    </p>
    <p>
      Upload starts at file selection and ends when the peer lists the file. The download begins at
      the peer’s Download command. The test checks file contents after timing. Upload and download
      rates divide the file size by elapsed time, including local work. The table shows the newer
      build. Negative changes mean less time.
    </p>
    <p>
      {#if objects}The object storage tests compare 3a3f641 and c2666a4 on PostgreSQL 19 with a
        synchronous standby and RustFS on NVMe.
      {:else}The file storage tests compare 7bfbf49 and c3b9a2c. Local NFS uses PostgreSQL 19 and a
        RAM-backed NFS 4.1 export. The other profiles use SQLite and local disk.
      {/if}{" "}File and object storage used different builds.
    </p>
    <table>
      <thead>
        <tr>
          <th scope="col">Elapsed time</th><th scope="col">Run 1</th><th scope="col">Run 2</th><th
            scope="col"
          >
            Run 3
          </th>
        </tr>
      </thead>
      <tbody>
        {#each ["Before", "After"] as build, i}
          {#each [visible, up, down] as readings, j}
            <tr>
              <th scope="row">{["Listed locally", "Upload", "Download"][j]} · {build}</th>
              {#each readings[i] as sample}<td>{fmt(sample, 3)} s</td>{/each}
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
</details>
