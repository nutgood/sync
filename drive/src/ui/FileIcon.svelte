<script lang="ts">
  import { BookOpen, File, FileArchive, FileCode2, FileMusic, FileSpreadsheet, FileText, FileVideo, Image, NotebookPen, Presentation } from "@lucide/svelte";
  import { fileType } from "../common";
  import type { Entry } from "../types";
  let {entry, size = 35}: { entry: Pick<Entry,"kind"|"media"|"name">; size?:number } = $props();
  const icons = { book: BookOpen, image: Image, file: File, audio: FileMusic, video: FileVideo, sheet: FileSpreadsheet,
    word: FileText, slides: Presentation, text: FileText, archive: FileArchive, code: FileCode2, pdf: FileText, document: NotebookPen };
  const type = $derived(fileType(entry));
  const Icon = $derived(type === "folder" ? File : icons[type]);
</script>

{#if type === "folder"}
  <svg aria-hidden="true" class="folder-icon" width={size} height={size} viewBox="0 0 48 44">
    <path d="M3 8a5 5 0 0 1 5-5h10c1.6 0 2.6.5 3.8 1.7l3 3.2c.9 1.1 1.8 1.5 3.2 1.5H40a5 5 0 0 1 5 5V34a6 6 0 0 1-6 6H9a6 6 0 0 1-6-6Z" fill="#3974EF"/>
    <rect x="6" y="12" width="36" height="18" rx="2" fill="#DBEBFF"/>
    <path d="M2 19a4 4 0 0 1 4-4h36a4 4 0 0 1 4 4l-1 15a6 6 0 0 1-6 6H9a6 6 0 0 1-6-6Z" fill="#72ACFF"/>
    <path d="M3.1 35h41.8a6 6 0 0 1-5.9 5H9a6 6 0 0 1-5.9-5Z" fill="#639FFE"/>
  </svg>
{:else}
  <span class={"type-icon type-" + type}><Icon size={size * .78} strokeWidth={1.7}/></span>
{/if}
