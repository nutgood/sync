export type Links={
  lesson?:string;
  source?:string;
  table?:string;
  see?:string[];
};
export type Term=Links&{
  name:string;
  also:string;
  example:string;
  detail:string;
};
export type Section={title:string;terms:(Term&{lesson:string})[]};
export function term(name:string,also:string,example:string,detail:string,links:Links={}):Term{
  return {name,also,example,detail,...links};
}
export function section(title:string,links:Links&{lesson:string},terms:Term[]):Section{
  return {title,terms:terms.map(t=>({...links,...t,lesson:t.lesson??links.lesson}))};
}
