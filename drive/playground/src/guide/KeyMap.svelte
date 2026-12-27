<script lang="ts">
  import { tick } from "svelte";
  import { ArrowLeft, ArrowRight, ArrowUpRight, BookOpen, ChevronRight, KeyRound, LockKeyhole, X } from "@lucide/svelte";
  import { lessons } from "./course.svelte";
  import { origins, destinations, keyPath, steps, type KeyStep } from "./key-paths";
  import { named } from "./terms";
  import { purposes } from "../purposes";
  import Source from "../Source.svelte";

  let { next, current }: { next:(id:string) => void; current?:string } = $props();
  let dialog = $state<HTMLDialogElement>();
  let visible = $state(false);
  let first = $state(0);
  let goal = $state(0);
  let index = $state(0);
  let route = $derived(keyPath(origins[first], destinations[goal]));
  let step: KeyStep = $derived(steps[route.path[index]]);
  let term = $derived(named.get(step.term)!);
  let lesson = $derived(lessons.find(l => l.id === step.lesson)!);
  let last = $derived(index === route.path.length - 1);
  let list = $state<HTMLDivElement>()!;
  let scrollArea = $state<HTMLDivElement>()!;

  export async function show() {
    visible = true;
    await tick();
    dialog?.showModal();
    await select(index);
  }

  async function select(i: number) {
    index = i;
    await tick();
    if (!visible || !list) return;
    const selected = list.querySelector<HTMLButtonElement>("[aria-current=step]");
    if (selected) {
      const box = selected.getBoundingClientRect();
      const area = list.getBoundingClientRect();
      if (box.top < area.top || box.bottom > area.bottom) list.scrollTop += box.top - area.top;
      if (box.left < area.left || box.right > area.right) list.scrollLeft += box.left - area.left;
    }
    if (scrollArea) {
      // In a short, narrow window, keep the new explanation in sight even
      // when the start and destination controls take more than half the page.
      scrollArea.scrollTop = 0;
      const text = scrollArea.querySelector<HTMLElement>(".step");
      if (text && list) {
        const top = scrollArea.getBoundingClientRect().top;
        const hidden = text.getBoundingClientRect().bottom - top - scrollArea.clientHeight;
        if (hidden > 0) scrollArea.scrollTop = Math.min(hidden + 8, list.getBoundingClientRect().top - top);
      }
    }
  }

  function choose(start: number, end: number) {
    first = start;
    goal = end;
    void select(route.blocked ? route.path.length - 1 : 0);
  }

  function openLesson() {
    dialog?.close();
    next(lesson.id);
  }
</script>

<svelte:window onhashchange={() => dialog?.close()}/>
{#if visible}
  <dialog class="key-map" bind:this={dialog} aria-labelledby="map-title" onclose={() => visible = false}>
    <div class="heading">
      <span class="symbol"><KeyRound size={20}/></span>
      <h2 id="map-title">Key map</h2>
      <button class="icon" aria-label="Close key map" onclick={() => dialog?.close()}><X size={19}/></button>
    </div>
    <div class="scroll-area" bind:this={scrollArea}>
      <div class="controls">
        <p>Pick a starting point and a task. The map shows which keys you need in a private space. You still need permission to get the records.</p>
        <div class="pickers">
          <label>Start with
            <select value={first} onchange={e => choose(Number(e.currentTarget.value), goal)}>
              {#each origins as item, i}<option value={i}>{item.name}</option>{/each}
            </select>
          </label>
          <ArrowRight size={19}/>
          <label>Try to
            <select value={goal} onchange={e => choose(first, Number(e.currentTarget.value))}>
              {#each destinations as item, i}<option value={i}>{item.name}</option>{/each}
            </select>
          </label>
        </div>
      </div>
      <div class="body-map">
        <div class="route" role="group" aria-label="Steps on the key map" bind:this={list}>
          {#each route.path as key, i}
            <button class={{ reached:i < index, stop:key === "noKey" }} aria-current={index === i ? "step" : undefined}
              aria-label={steps[key].title} title={steps[key].title} onclick={() => select(i)}>
              <span class="number">{#if key === "noKey"}<LockKeyhole size={13}/>{:else}{i + 1}{/if}</span>
              <span class="step-title">{steps[key].title}</span>
              {#if index === i}<ChevronRight size={16}/>{/if}
            </button>
          {/each}
        </div>
        <section class="detail" aria-label="How this key works">
          {#key step}
            <div class="step" aria-live="polite">
              <div class={["small", {blocked: last && route.blocked}]}>
                {#if last && route.blocked}Access stops here{:else}Step {index+1} of {route.path.length}{/if}
              </div>
              <h3>{step.title}</h3>
              <p>{step.detail}</p>
              {#if route.blocked && last}
                <p>To {destinations[goal].name.toLowerCase()}, try a phone with access to this space.</p>
              {/if}
            </div>
            <details>
              <summary>{term.name}</summary>
              <div class="aliases">{term.also}</div>
              <p>{term.example}</p>
              {#each term.detail.split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
              {#if step.purpose?.length}
                <h4>Labels in the code</h4>
                {#each step.purpose as label}
                  {const purpose = $derived(purposes.find(p => p.context === "fsync " + label + " v1")!)}
                  <div class="job">
                    <code>{purpose.context}</code>
                    <span>{purpose.output} · {purpose.bytes} bytes</span>
                  </div>
                {/each}
              {/if}
            </details>
            <div class="links">
              <button class="text-btn" onclick={openLesson}>
                <BookOpen size={15}/>
                <span>{current === lesson.id ? "Back to" : "Open lesson"} · {lesson.short}</span>
                <ArrowUpRight size={14}/>
              </button>
              <Source topic={step.source} title={step.title}/>
            </div>
          {/key}
        </section>
      </div>
    </div>
    <div class="bottom">
      <button class="btn" disabled={!index} onclick={() => select(index - 1)}><ArrowLeft size={15}/>Previous</button>
      {#if last && route.blocked}
        <button class="btn primary" onclick={() => choose(0, goal)}>Try a paired phone<ArrowRight size={15}/></button>
      {:else if last}
        <button class="btn primary" onclick={openLesson}>Try the lesson<ArrowRight size={15}/></button>
      {:else}
        <button class="btn primary" onclick={() => select(index + 1)}>Next step<ArrowRight size={15}/></button>
      {/if}
    </div>
  </dialog>
{/if}

<style>
  dialog.key-map { width:min(855px, calc(100vw - 36px)); padding:0; max-height:calc(100dvh - 40px); color:var(--ink); overflow:hidden }
  dialog.key-map[open] { display:flex; flex-direction:column }
  .heading, .bottom, .pickers, .route button, .job { display:flex; gap:12px; align-items:center }
  .heading, .bottom { padding:16px 22px; flex-shrink:0; border-bottom:1px solid var(--border) }
  h2 { font-size:19px; letter-spacing:-.5px }
  .symbol { display:grid; place-items:center; width:34px; height:34px; border-radius:9px; background:#f1edff; color:var(--primary) }
  .heading button { margin-left:auto }
  .scroll-area { min-height:0; overflow:auto; overscroll-behavior:contain }
  .controls { padding:17px 24px 23px }
  p { font-size:14px; color:#475572; line-height:1.58; max-width:80ch }
  .pickers { margin-top:14px; color:#737c94; gap:20px }
  .pickers :global(svg) { margin-top:25px }
  label { font-size:12.5px; font-weight:550; color:var(--secondary); flex:1; min-width:0 }
  select { margin-top:6px; font-size:14px; width:100%; padding:10px; border:1px solid #d6dcea; color:var(--ink); border-radius:9px; background:#fafbfe }
  .body-map { display:grid; grid-template-columns:minmax(240px,37%) minmax(0,1fr); border-top:1px solid var(--border) }
  .route { min-height:348px; border-right:1px solid var(--border); padding:15px 13px; background:#f7f8fc; display:flex; flex-direction:column; gap:4px; overflow:auto; overscroll-behavior:contain }
  .route button { border:1px solid transparent; color:var(--secondary); min-height:40px; font-weight:520; font-size:13px; border-radius:9px; padding:8px; text-align:left; line-height:1.45; gap:10px; position:relative }
  .route .number { width:22px; height:22px; flex:none; display:grid; place-items:center; font-size:11px; font-weight:610; background:#e9ecf5; color:#515e7c; border-radius:50% }
  .route button + button::before { content:""; position:absolute; top:calc(-50% + 10px); left:18px; height:calc(50% - 7px); border-left:1px solid #d1d7e5 }
  .route button[aria-current], .route button:hover { color:#4d32c4; border-color:#ded7fc; background:white }
  .route button[aria-current] { box-shadow:0 1px 3px #3026500a }
  .route button[aria-current] .number { background:var(--primary); color:white }
  .route button.reached .number { background:#e6e1fb; color:#573ac2 }
  .route button.stop[aria-current] .number { background:#a2531d }
  .route button :global(svg) { flex-shrink:0 }
  .step-title { flex:1 }
  .route button > :global(svg) { margin-left:auto }
  .detail { min-width:0; padding:24px 27px; overflow-wrap:anywhere }
  .small { font-size:12px; color:var(--primary); font-weight:610 }
  .small.blocked { color:#a14e16 }
  h3 { font-size:21px; letter-spacing:-.4px; margin:6px 0 10px }
  details { margin:20px 0 15px; background:#f7f8fc; padding:13px 15px; border-radius:10px; color:var(--ink) }
  summary { cursor:pointer; font-weight:580; font-size:14px }
  details p { font-size:13px; margin-top:7px }
  .aliases { font-size:12px; color:var(--secondary); margin-top:6px }
  h4 { margin:17px 0 4px; font-size:12px; line-height:1.45 }
  .job { flex-wrap:wrap; gap:5px; font-size:12px; line-height:1.55; justify-content:space-between; padding-top:6px }
  .job code { color:var(--primary); font-family:var(--mono) }
  .links { display:flex; flex-wrap:wrap; gap:9px 17px; margin-top:20px }
  .links button { text-align:left }
  .bottom { justify-content:space-between; border:0; border-top:1px solid var(--border); padding-block:13px }
  @media(max-width:680px), (max-height:560px) {
    dialog.key-map { width:calc(100vw - 16px); max-height:calc(100dvh - 18px) }
    .heading, .bottom { padding:10px 13px }
    .body-map { grid-template-columns:minmax(0,1fr) }
    .controls { padding:12px 14px }
    p { font-size:13px }
    .pickers { display:grid; gap:7px; grid-template-columns:1fr; margin-top:9px }
    .pickers :global(svg) { display:none }
    label { display:grid; align-items:center; grid-template-columns:74px minmax(0,1fr); text-align:left }
    select { margin-top:0; font-size:12.5px; padding:8px 3px }
    .route { flex-direction:row; min-height:auto; gap:0; padding:7px; border:0; border-bottom:1px solid var(--border) }
    .route button { flex:1; min-width:0; max-width:52px; border-radius:8px; min-height:36px; justify-content:center; padding:2px; outline-offset:-2px }
    .step-title, .route button > :global(svg), .route button + button::before { display:none }
    .detail { padding:15px }
    h3 { font-size:19px }
    .links { margin-top:13px }
    details { margin-block:12px }
    .bottom .btn { gap:4px; font-size:12px; padding:9px }
  }
  @media(max-height:560px) {
    dialog.key-map { width:min(855px, calc(100vw - 16px)); max-height:calc(100dvh - 12px) }
    .heading, .bottom { padding-block:4px }
    .route { padding:4px 7px }
    .detail { padding:9px 14px 14px }
    h3 { font-size:17px; margin:4px 0 6px }
    p { font-size:13px; line-height:1.45 }
  }
  @media(min-width:500px) and (max-height:560px) {
    .scroll-area { display:grid; grid-template-columns:minmax(187px, 34%) minmax(0, 1fr); align-items:start }
    .controls { display:flex; flex-direction:column-reverse; padding:10px 13px; gap:10px }
    .controls p { font-size:12px }
    .pickers { margin:0; gap:9px }
    label { display:block; font-size:12px }
    select { margin-top:3px; padding:6px 3px; min-width:0 }
    .body-map { border:0; border-left:1px solid var(--border) }
  }
</style>
