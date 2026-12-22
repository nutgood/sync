<script lang="ts">
  import { ArrowDown, ArrowUp, ArrowUpDown, ChevronDown, LayoutGrid, List } from "@lucide/svelte";
  import { anchor, orders, type MenuAnchor, type Order } from "./library";
  import Menu from "./Menu.svelte";
  import Option from "./Option.svelte";
  import IconButton from "./ui/IconButton.svelte";

  let {grid, setGrid, order, change}: {
    grid: boolean; setGrid: (grid: boolean) => void; order: Order; change: (order: Order) => void;
  } = $props();
  let menu = $state<MenuAnchor>();
  const Direction = $derived(order.reverse ? ArrowDown : ArrowUp);
  const fields = Object.keys(orders) as Order["by"][];
</script>

<div class="view-controls">
  <button type="button" class="order-button" aria-label={"Sort by " + orders[order.by]} aria-haspopup="menu"
    aria-expanded={!!menu} onclick={e => menu = anchor(e)}>
    <Direction size={15}/>{orders[order.by]} <ChevronDown size={14}/>
  </button>
  {#if menu}
    <Menu at={menu} close={() => menu = undefined}>
      {#each fields as by (by)}
        <Option icon={ArrowUpDown} selected={order.by === by}
          action={() => change({by, reverse:by === order.by ? !order.reverse : by !== "name"})}>{orders[by]}</Option>
      {/each}
      <hr/>
      <Option icon={ArrowUp} selected={!order.reverse} action={() => change({...order,reverse:false})}>Ascending</Option>
      <Option icon={ArrowDown} selected={order.reverse} action={() => change({...order,reverse:true})}>Descending</Option>
    </Menu>
  {/if}
  <div class="layout-switch">
    <IconButton aria-pressed={grid} label="Grid view" onclick={() => setGrid(true)}><LayoutGrid size={17}/></IconButton>
    <IconButton aria-pressed={!grid} label="List view" onclick={() => setGrid(false)}><List size={18}/></IconButton>
  </div>
</div>
