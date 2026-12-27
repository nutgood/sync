<script lang="ts">
  const uid=$props.id();
  let { kind, lit=true }: {kind:"server"|"phone"|"laptop";lit?:boolean}=$props();
</script>

<svg viewBox="0 0 200 150" fill="none" aria-hidden="true" class={{dim:!lit}} stroke-linejoin="round" stroke-linecap="round">
  <defs>
    <linearGradient id={uid+"-violet"} x1="0" y1="0" x2=".9" y2="1">
      <stop stop-color="#eeeaff"/><stop offset="1" stop-color="#a99aff"/>
    </linearGradient>
    <linearGradient id={uid+"-screen"} x1="0" y1=".2" x2="1" y2=".9">
      <stop stop-color="#352976"/><stop offset="1" stop-color="#7663e7"/>
    </linearGradient>
    <linearGradient id={uid+"-front"} x1=".1" y1="0" x2=".1" y2="1">
      <stop stop-color="#475769"/><stop offset="1" stop-color="#23384b"/>
    </linearGradient>
    <linearGradient id={uid+"-top"} x1=".1" y1="0" x2=".85" y2=".9">
      <stop stop-color="#b0f4ed"/><stop offset="1" stop-color="#61c9c2"/>
    </linearGradient>
    <linearGradient id={uid+"-phone"} x1=".1" y1=".4" x2="1" y2="1">
      <stop stop-color="#243569"/><stop offset="1" stop-color="#3060aa"/>
    </linearGradient>
    <linearGradient id={uid+"-edge"} x1="0" y1="0" x2=".2" y2="1">
      <stop stop-color="#e8f4ff"/><stop offset="1" stop-color="#79c6ff"/>
    </linearGradient>
  </defs>
  {#if kind==="laptop"}
    <g transform="translate(198,3) scale(-1,1)">
      <path d="M16 111 63 84 181 114 128 144Z" fill="#080822" opacity=".44"/>
      <!-- Lid and display. -->
      <path d="M58 78 65 14Q66 8 70 7L76 5Q78 4 83 6L178 32Q183 33 182 40L174 106 163 110Z" fill="#7768ba" stroke="#cbbfff"/>
      <path d="M59 79 65 15Q66 8 72 10L170 36Q176 38 175 44L167 110Z" fill={"url(#"+uid+"-violet)"} stroke="#e8e4ff" stroke-width="1.5"/>
      <g transform="matrix(1 .28 -.1 .94 71 16)">
        <rect width="98" height="64" rx="3.5" fill={"url(#"+uid+"-screen)"} stroke="#5c4caf"/>
        <path d="M88 11H11M86 53H11" stroke="#998bf8" opacity=".56"/>
        <rect x="14" y="17" width="69" height="31" rx="4" fill="#372d7a" opacity=".78"/>
        <path d="M73 25H64L61 22H51V39H73Z" fill="#c7bbff"/>
        <path d="M51 28H73L76 40H54Z" fill="#f1f0ff"/>
        <path d="M42 27H23M42 33H19M42 39H29" stroke="#aea3fb" stroke-width="2.6"/>
        <circle cx="87" cy="6" r="1.5" fill="#cbbeff"/>
        <circle cx="82" cy="6" r="1.5" fill="#cbbeff"/>
      </g>
      <!-- Aluminum base, inset keyboard and trackpad. -->
      <path d="M12 106V113Q12 115 17 117L116 143Q120 144 125 141L171 114 174 106 67 80Z" fill="#7969bd" stroke="#beafff"/>
      <path d="M13 105 57 78Q60 76 63 77L171 107 123 135Q120 137 116 136L14 109Q10 108 13 105Z" fill={"url(#"+uid+"-violet)"} stroke="#eeeaff" stroke-width="1.3"/>
      <path d="M40 99 66 84 152 107 125 122Z" fill="#6758a9"/>
      <path d="M48 94 135 117M57 89 144 112M75 86 48 101M85 89 58 104M95 92 68 107M105 94 78 109M115 97 88 112M125 99 98 114M135 102 108 117M145 105 118 120" stroke="#c3b7ff" stroke-width="1.45"/>
      <path d="M54 116 68 108 96 116 82 124Z" fill="#a59add" stroke="#998bcf"/>
      <path d="M14 113 117 140" stroke="#c0b6fa" stroke-width="1.4"/>
      <path d="M134 131 146 124M151 121 155 118.6" stroke="#352e64" stroke-width="2.3"/>
    </g>
  {:else if kind==="server"}
    <path d="M19 107 99 70 181 107 99 147Z" fill="#060d1d" opacity=".46"/>
    {#each [2,1,0] as layer}
      <g transform={'translate(0,'+(layer*23)+')'}>
        <path d="M32 43 32 61Q32 65 36 67L95 94Q100 96 105 94L164 67Q168 65 168 61V43L100 63Z" fill={"url(#"+uid+"-front)"} stroke="#83d4ce" stroke-width="1.45"/>
        <path d="M100 94 100 73 167 42V62Q166 65 163 66L105 93Z" fill="#1c4854" opacity=".97"/>
        <path d="M35 40 94 13Q100 10 106 13L165 40Q171 43 165 46L105 73Q100 76 95 73L35 46Q29 43 35 40Z" fill={layer===0?"url(#"+uid+"-top)":"#469996"} stroke="#9df2df" stroke-width="1.55"/>
        <g transform="matrix(1 .45 0 1 42 57)">
          <circle r="2.3" fill="#64ffcf"/><circle cx="7.5" r="2.3" fill="#64ffcf"/>
          <rect x="20" y="-1.8" width="26" height="3.6" rx="1.8" fill="#102839"/>
        </g>
        {#each [0,1,2,3,4,5,6] as vent}
          <path d={'M'+(125+vent*5)+' '+(70-vent*2.3)+'v6'} stroke="#62b8ba" stroke-width="2.4"/>
        {/each}
      </g>
    {/each}
    <g transform="translate(100,42) scale(1 .79)">
      <path d="M-20 -7V9C-20 21 20 21 20 9V-7" fill="#1c6869"/>
      <ellipse cy="-8" rx="20" ry="9" stroke="#237374" stroke-width="3" fill="#d6fff3"/>
      <path d="M-20 1C-20 13 20 13 20 1" stroke="#91e1cd" stroke-width="2.3"/>
    </g>
  {:else}
    <path d="M40 108 92 93 161 119 104 143Z" fill="#090d20" opacity=".54"/>
    <g transform="matrix(1 .40 -.20 .96 83 4)">
      <rect x="-7" y="4" width="74" height="113" rx="11" stroke="#a7d8ff" stroke-width="1.3" fill="#537faf"/>
      <rect width="74" height="113" rx="11" fill={"url(#"+uid+"-edge)"} stroke="#dcf2ff" stroke-width="1.65"/>
      <rect x="5" y="5" width="64" height="103" rx="7" fill={"url(#"+uid+"-phone)"} stroke="#395784"/>
      <rect x="28" y="8" width="18" height="4.6" rx="2.3" fill="#172449"/>
      <path d="M-7 29V39M-7 45V50" stroke="#b6dcff" stroke-width="2.2"/>
      <rect x="13" y="23" width="47" height="29" rx="4" fill="#90ccff"/>
      <path d="M17 46 30 34 38 41 44 36 56 46Z" fill="#3774bc"/>
      <circle cx="48" cy="30" r="4" fill="#e7f7ff"/>
      {#each [0,1,2] as item}
        <g transform={'translate(13,'+(60+item*12)+')'}>
          <rect width="8" height="8" rx="2" fill={item===1?"#94b9ff":"#87ecdc"}/>
          <path d="M14 2H44M14 6H32" stroke="#a3cdff" stroke-width="2"/>
        </g>
      {/each}
      <path d="M26 102H48" stroke="#d7ebff" stroke-width="2.4"/>
    </g>
  {/if}
</svg>

<style>
  svg {display:block;width:100%;height:100%;overflow:visible;pointer-events:none;transition:opacity .2s,filter .2s}
  .dim {opacity:.6;filter:grayscale(.84)}
</style>
