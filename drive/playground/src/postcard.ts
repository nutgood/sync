// A small offline file fixture, drawn locally so the user can inspect a
// real PNG and repeat a replacement without downloading any external assets.
export function postcard(dusk=false){
  const frame=document.createElement("canvas");
  frame.width=800;
  frame.height=480;
  const c=frame.getContext("2d")!;
  let seed=437;
  const random=()=>((seed=(Math.imul(seed,1664525)+1013904223)>>>0)/4294967296);
  const gradient=(y:number,end:number,colors:string[])=>{
    const g=c.createLinearGradient(0,y,0,end);
    colors.forEach((color,i)=>g.addColorStop(i/(colors.length-1),color));
    c.fillStyle=g;c.fillRect(0,y,800,end-y);
  };
  const disc=(x:number,y:number,r:number,color:string)=>{
    c.fillStyle=color;
    c.beginPath();c.arc(x,y,r,0,2*Math.PI);c.fill();
  };
  gradient(0,308,dusk?["#1b2559","#694998","#fc978d"]:["#82cbe7","#f7dba5","#ffad73"]);
  if(dusk)for(let i=0;i<100;i++)disc(random()*800,random()*162,random()*1.35,"#ffffffab");
  const sun=dusk?252:540;
  for(let i=4;i>0;i--)disc(sun,138,42+i*16,"#fff6d723");
  disc(sun,138,48,dusk?"#fff4d8":"#fffdd7");
  const ridge=(y:number,depth:number,freq:number,color:string)=>{
    c.fillStyle=color;c.beginPath();c.moveTo(-1,310);
    for(let x=0;x<=800;x+=4){
      c.lineTo(x,y+depth*(Math.sin(x*freq)+.4*Math.sin(x*freq*2.5)+.16*Math.sin(x*.059))+random()*4);
    }
    c.lineTo(800,310);c.fill();
  };
  ridge(182,38,.0173,dusk?"#844b87":"#d99b7b");
  ridge(225,26,.013,dusk?"#573f82":"#888da4");
  ridge(266,20,.022,dusk?"#293869":"#43668a");
  gradient(296,480,dusk?["#ef9abc","#524687","#22275b"]:["#ffdc98","#97c6cf","#4782a3"]);
  for(let i=0;i<720;i++){
    const x=random()*800,y=300+random()*180;
    c.fillStyle=Math.abs(x-sun)<(y-240)*.37?"#fff3c5b3":"#ffffff32";
    c.fillRect(x,y,random()*37+5,random()*2+.6);
  }
  c.fillStyle=dusk?"#161940":"#183e59";
  for(const side of [1,-1]){
    c.save();
    if(side===-1){c.translate(800,32);c.scale(-1,1)}
    c.beginPath();c.moveTo(0,240);c.lineTo(245,360);c.lineTo(0,420);c.fill();
    for(let i=0;i<90;i++){
      const x=random()*229,h=(240-x)*(.28+random()*.8);
      for(let layer=0;layer<4;layer++){
        const top=269+x*.4-h+layer*h*.17;
        const w=h*(.06+.026*layer);
        c.beginPath();c.moveTo(x,top);c.lineTo(x-w,top+h*.51);c.lineTo(x+w,top+h*.51);c.fill();
      }
    }
    c.restore();
  }
  // A light grain makes the resulting test file span multiple chunks.
  const pixels=c.getImageData(0,0,800,480);
  for(let i=0;i<pixels.data.length;i+=4){
    const grain=random()*13-6.5;
    for(let j=0;j<3;j++)pixels.data[i+j]+=grain;
  }
  c.putImageData(pixels,0,0);
  return frame.toDataURL("image/png").split(",")[1];
}
