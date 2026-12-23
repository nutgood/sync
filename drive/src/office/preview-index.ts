export const normalize=(s:string)=>s.normalize().toLocaleLowerCase();

// Keep a small text cache for the next query. For the current query retain
// just the decision per version, even after the text itself is evicted.
export class PreviewIndex {
  private text=new Map<string,string>();
  private examined=new Map<string,boolean|null>();
  private query="";
  private reads=0;

  page<T>(query:string,items:T[],key:(item:T)=>string,budget:number){
    if(this.query!==query){
      this.query=query;
      this.examined.clear();
      this.reads=0;
    }
    const hits=new Set<string>();
    const batch:T[]=[];
    let searched=0,remaining=0;
    for(const item of items){
      const id=key(item);
      let matched=this.examined.get(id);
      if(matched===undefined){
        const text=this.text.get(id);
        if(text===undefined){
          if(this.reads+batch.length<budget) batch.push(item);
          else remaining++;
          continue;
        }
        matched=text.includes(query);
        this.examined.set(id,matched);
      }
      if(matched!==null) searched++;
      if(matched) hits.add(id);
    }
    return {hits,batch,searched,remaining};
  }

  // A temporary read failure counts against this batch, but the
  // version is still eligible when the user retries.
  failed(){this.reads++;}

  record(id:string,value?:string){
    this.reads++;
    const text=value===undefined?undefined:normalize(value);
    const matched=text===undefined?null:text.includes(this.query);
    this.examined.set(id,matched);
    if(text!==undefined){
      if(this.text.size>=512) this.text.delete(this.text.keys().next().value!);
      this.text.set(id,text);
    }
    return matched;
  }
}
