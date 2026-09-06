const {build,hash}=require('./model.js');
const TITLE='The Lantern Works';
let cachedKey='',model=null;
const ink='#e7e8dc',muted='#8ca6a6';
function box(c,x,y,w,h,r,fill,stroke){c.beginPath();c.roundRect(x,y,w,h,r);if(fill){c.fillStyle=fill;c.fill();}if(stroke){c.strokeStyle=stroke;c.stroke();}}
function line(c,x,y,X,Y,color,width=1){c.strokeStyle=color;c.lineWidth=width;c.beginPath();c.moveTo(x,y);c.lineTo(X,Y);c.stroke();}
function text(c,s,x,y,size=12,color=ink,font='sans-serif'){c.fillStyle=color;c.font=size+'px '+font;c.textAlign='left';c.fillText(String(s||''),x,y);}
function short(c,s,w){s=String(s||'');if(c.measureText(s).width<=w)return s;while(s.length&&c.measureText(s+'…').width>w)s=s.slice(0,-1);return s+'…';}
function fitted(c,s,x,y,w,size=12,color=ink,font='sans-serif'){c.font=size+'px '+font;text(c,short(c,s,w),x,y,size,color,font);}
function wheel(c,x,y,r,t,col){c.save();c.translate(x,y);c.rotate(t);c.strokeStyle=col;c.lineWidth=2;c.beginPath();c.arc(0,0,r,0,Math.PI*2);c.stroke();for(let j=0;j<8;j++){const a=j*Math.PI/4;line(c,Math.cos(a)*r*.4,Math.sin(a)*r*.4,Math.cos(a)*(r+4),Math.sin(a)*(r+4),col,2);}c.beginPath();c.arc(0,0,r*.3,0,7);c.stroke();c.restore();}
function pathPoint(a,b,t){const mid=(a.y+b.y)/2;const q=1-t;return {x:q*q*q*a.x+3*q*q*t*a.x+3*q*t*t*b.x+t*t*t*b.x,y:q*q*q*a.y+3*q*q*t*mid+3*q*t*t*mid+t*t*t*b.y};}
function route(c,a,b,color){c.strokeStyle=color;c.beginPath();c.moveTo(a.x,a.y);c.bezierCurveTo(a.x,(a.y+b.y)/2,b.x,(a.y+b.y)/2,b.x,b.y);c.stroke();}
function operation(c,x,y,a,p,col){c.save();c.translate(x,y);c.strokeStyle=col;c.fillStyle=col;c.lineWidth=2;
 if(/read|search|query/.test(a)){const sx=-30+p*60;c.globalAlpha=.13;c.beginPath();c.moveTo(sx,-30);c.lineTo(sx-25,24);c.lineTo(sx+25,24);c.closePath();c.fill();c.globalAlpha=1;line(c,sx,-30,sx,24,col,2);c.beginPath();c.arc(sx,-32,6,0,7);c.stroke();}
 else if(/edit|write|file_change/.test(a)){line(c,-35,-28,35,-28,col);const px=-30+p*60;line(c,px,-28,px,12,col,4);for(let i=0;i<5;i++)line(c,-28+i*13,25,-20+i*13,25,col,3);}
 else if(a==='create'){for(let i=0;i<5;i++){const yy=26-i*11;box(c,-27,yy,54,7,2,i/5<=p?col:'#233c40');}line(c,0,-42,0,-28,col);line(c,-7,-35,7,-35,col);}
 else if(a==='delete'){for(let i=0;i<8;i++){c.globalAlpha=1-p*.65;c.fillRect(-28+i*8,8+p*(12+i%3*8),4,12);}c.globalAlpha=1;line(c,-32,-20,32,-20,col,4);line(c,-8,-30,8,-30,col,3);}
 else if(/build|test|execute/.test(a)){wheel(c,-15,0,19,p*6.28,col);wheel(c,22,12,13,-p*6.28,col);if(a==='test'){line(c,-30,34,-23,40,col);line(c,-23,40,-12,27,col);}}
 else if(/push|deploy|remote|network/.test(a)){line(c,0,30,0,-32,col,3);line(c,0,-32,-9,-20,col,3);line(c,0,-32,9,-20,col,3);box(c,-9,25-p*50,18,12,3,col);}
 else if(/commit|vcs/.test(a)){for(let i=0;i<3;i++)box(c,-28+i*12,-14+i*9,40,12,3,null,col);line(c,-36,28,38,28,col,2);}
 else if(a==='media'){box(c,-32,-23,64,46,4,null,col);c.beginPath();c.moveTo(-26,17);c.lineTo(-10,-4);c.lineTo(2,9);c.lineTo(15,-12);c.lineTo(27,17);c.stroke();}
 else {wheel(c,0,0,26,p*3.14,col);line(c,-38,32,38,32,col);}
 c.restore();}
const {drawAgentAvatar}=require('./avatar.js');
module.exports.render=({ctx:c,scene={},time=0,width=1200,height=800,camera={},playhead,interaction={},reducedMotion=false,avatars={}})=>{
 const key=JSON.stringify([scene.entities||[],scene.relations||[],scene.events||[]]);if(key!==cachedKey||!model){model=build(scene);cachedKey=key;}
 const m=model, end=m.events.length?m.events[m.events.length-1].ts:0, now=Number.isFinite(playhead)?playhead:end,ambient=reducedMotion?0:time*.001;
 const history=new Map(),counts=new Map(),latest=new Map();let observed=0,unlocated=0;
 for(const ev of m.events){if(ev.ts>now)break;observed++;const r=m.resolved.get(ev.id);if(r.dest.id.startsWith('station:'))unlocated++;counts.set(r.dest.id,(counts.get(r.dest.id)||0)+1);latest.set(r.dest.id,ev);const id=ev.agent_id||ev.agent||'unknown';const h=history.get(id)||[];h.push(ev);history.set(id,h);}
 c.save();c.setTransform(1,0,0,1,0,0);c.fillStyle='#0a1b25';c.fillRect(0,0,width,height);c.restore();
 c.save();c.translate(Number.isFinite(camera.x)?camera.x:0,Number.isFinite(camera.y)?camera.y:0);const k=Number.isFinite(camera.k)&&camera.k>0?camera.k:1;c.scale(k,k);c.textBaseline='alphabetic';c.lineWidth=1;
 const hits=[],agents=[];const hit=(b,purpose)=>hits.push({id:b.id,label:b.label,purpose:purpose||b.purpose||b.kind,path:b.path||'',x:b.x,y:b.y,w:b.w,h:b.h});
 for(let j=0;j<36;j++){const y=145+j*(m.bounds.h-145)/36;c.strokeStyle='#254451';c.globalAlpha=.25;c.beginPath();for(let i=0;i<46;i++){const x=i*40,yy=y+Math.sin(i*.48+j*.7+ambient*.15)*7;if(i===0)c.moveTo(x,yy);else c.lineTo(x,yy);}c.stroke();}c.globalAlpha=1;
 text(c,'CLARP / LIVING FLEET',60,43,12,'#93babf','monospace');text(c,TITLE,58,93,44,'#ece8ce','Georgia');text(c,'Repositories are workshops. Agents sail between evidence and machinery.',61,123,15,muted);
 text(c,String(observed).padStart(3,'0'),1280,69,36,'#e9d8ac','Georgia');text(c,'RECORDED EVENTS',1370,58,10,muted,'monospace');text(c,unlocated+' without a located target',1370,79,12,'#d4b98d');text(c,'Commands show intent; outcomes are not inferred.',1280,114,12,muted);
 text(c,(scene.host||'workstation-a')+' / LOCAL WORKSHOPS',60,181,13,'#a0cfc1','monospace');text(c,'GITHUB / REMOTE HARBOR',1280,181,13,'#c6b2f2','monospace');
 for(const rel of m.relations){const a=m.places.get(rel.from),b=m.places.get(rel.to);if(!a||!b)continue;const A={x:a.x+a.w,y:a.y+65},B={x:b.x,y:b.y+65};c.lineWidth=12;route(c,A,B,'#102d39');c.lineWidth=1;c.setLineDash([3,9]);route(c,A,B,'#9f92b170');c.setLineDash([]);text(c,'origin',1160,(A.y+B.y)/2-8,10,'#a79cbe','monospace');}
 for(const r of m.rooms){
  box(c,r.x-9,r.y+14,r.w+18,r.h+7,36,'#06151c');box(c,r.x-5,r.y+8,r.w+10,r.h,30,'#29434a','#435c5d');box(c,r.x,r.y,r.w,r.h,25,r.kind==='remote'?'#292c41':'#1b343b',r.color+'70');
  c.save();c.beginPath();c.roundRect(r.x+1,r.y+1,r.w-2,r.h-2,25);c.clip();for(let yy=r.y+88;yy<r.y+r.h;yy+=17)line(c,r.x+8,yy,r.x+r.w-8,yy,'#aac6b509');c.restore();
  text(c,r.label,r.x+24,r.y+33,24,r.color,'Georgia');fitted(c,r.path,r.x+24,r.y+54,r.w-48,10,muted,'monospace');line(c,r.x+24,r.y+72,r.x+r.w-24,r.y+72,r.color+'40');hit({...r,h:75},r.kind==='remote'?'Remote repository · '+r.org:'Local working checkout');
  if(r.kind==='remote'){text(c,r.org+' / REPOSITORY',r.x+24,r.y+98,10,muted,'monospace');const ev=latest.get(r.id),detail=ev?m.resolved.get(ev.id).detail:'No activity in this playback window';wheel(c,r.x+r.w-66,r.y+149,30,ev&&!reducedMotion?ambient*.35:0,r.color);fitted(c,detail,r.x+24,r.y+132,r.w-133,12,ink);text(c,ev?'Last command: '+ev.action:'Known origin connection',r.x+24,r.y+157,11,muted);text(c,'Result unknown',r.x+24,r.y+181,10,'#b2a3c8','monospace');}
  else if(!r.items.length){text(c,'An open workshop',r.x+26,r.y+120,17,'#b6c7bb','Georgia');text(c,'No concrete files recorded inside.',r.x+26,r.y+144,12,muted);for(let i=0;i<4;i++){line(c,r.x+28+i*45,r.y+170,r.x+59+i*45,r.y+170,r.color+'60',3);line(c,r.x+34+i*45,r.y+170,r.x+34+i*45,r.y+190,r.color+'40',2);}}
 }
 for(const b of m.cards){const ev=latest.get(b.id),active=ev&&now-ev.ts<18000,col=b.color;box(c,b.x,b.y+5,b.w,b.h-5,5,'#10272d');c.fillStyle='#c9cfb6';c.beginPath();c.moveTo(b.x+9,b.y+8);c.lineTo(b.x+37,b.y+8);c.lineTo(b.x+45,b.y+17);c.lineTo(b.x+45,b.y+60);c.lineTo(b.x+9,b.y+60);c.closePath();c.fill();line(c,b.x+37,b.y+8,b.x+37,b.y+18,'#657c72');for(let j=0;j<5;j++)line(c,b.x+15,b.y+26+j*5,b.x+35-(j%2)*8,b.y+26+j*5,'#607b76');fitted(c,b.label,b.x+56,b.y+22,b.w-63,13,ink);const room=m.places.get(b.room);const rel=String(b.path||'').replace(String(room?.path||'')+'/','');fitted(c,rel,b.x+56,b.y+40,b.w-63,9,muted,'monospace');fitted(c,b.purpose||'Recorded file',b.x+56,b.y+59,b.w-63,10,col);if(counts.has(b.id))text(c,counts.get(b.id)+' events',b.x+12,b.y+78,9,muted,'monospace');if(active){c.save();c.globalAlpha=.7;operation(c,b.cx,b.cy,ev.action,reducedMotion?.5:((now-ev.ts)/1600)%1,col);c.restore();}hit(b);}
 const sy=m.machinery[0].y;
 text(c,'THE ENGINE QUAY',60,sy-32,22,'#e0d8ba','Georgia');text(c,'Located by action when the recording loses the address',330,sy-33,13,muted);
 for(const s of m.machinery){const ev=latest.get(s.id),active=ev&&now-ev.ts<20000;box(c,s.x,s.y,s.w,s.h,22,'#173039',s.color+'65');box(c,s.x+12,s.y+12,s.w-24,91,14,'#10232c');operation(c,s.cx,s.y+55,ev?.action||({lens:'read',press:'edit',engine:'build',signal:'remote',vault:'vcs',fog:'unknown'}[s.kind]),active&&!reducedMotion?ambient%1:.5,s.color);text(c,s.label,s.x+16,s.y+128,17,s.color,'Georgia');text(c,s.purpose,s.x+16,s.y+147,10,muted,'monospace');text(c,(counts.get(s.id)||0)+' events · address unknown',s.x+16,s.y+166,10,muted);hit(s,'Actions grouped here have no confidently located target. '+s.purpose);}
 const fragments=m.fragments;box(c,60,sy+210,1646,89,14,'#122832','#34515b');text(c,'FRAGMENT CABINET',77,sy+235,10,'#d1bd99','monospace');text(c,fragments.length+' recorded paths with unverified type or completeness',77,sy+256,12,muted);text(c,'Inspect to see exact fragments; no missing suffix is invented.',77,sy+276,11,muted);
 for(let i=0;i<fragments.length;i++){const b=fragments[i],x=540+i%18*62,y=sy+224+Math.floor(i/18)*28;box(c,x,y,52,21,3,'#29404a','#5b6b70');text(c,String(i+1).padStart(2,'0'),x+6,y+14,9,'#b9b6a4','monospace');hits.push({id:b.id,label:b.label,path:b.path,purpose:'Recorded path fragment; completeness and object type unverified',x,y,w:52,h:21});}
 const occupants=new Map();
 for(const [id,h] of history){const ev=h[h.length-1],r=m.resolved.get(ev.id),b=r.dest;let prev=h.length-2;while(prev>=0&&m.resolved.get(h[prev].id).dest.id===b.id)prev--;const old=prev>=0?m.resolved.get(h[prev].id).dest:b;const n=occupants.get(b.id)||0;occupants.set(b.id,n+1);const offset=(n%3)*70-70;const A={x:old.cx,y:old.y-22},B={x:b.cx+offset,y:b.y-22-Math.floor(n/3)*75};const age=Math.max(0,now-ev.ts),progress=reducedMotion?1:Math.min(1,age/2000),p=pathPoint(A,B,progress*progress*(3-2*progress));const col=['#e7b77a','#9cdeca','#cab5ed','#e7aebf','#b7cbf5'][hash(id)%5],active=age<18000;
  if(active&&old.id!==b.id){c.lineWidth=2;route(c,A,B,col+'65');if(!reducedMotion)for(let j=0;j<3;j++){const q=pathPoint(A,B,(age/2600+j*.25)%1);box(c,q.x-3,q.y-2,6,4,2,col);}}
  drawAgentAvatar(c,p.x,p.y,ev.agent||id,col,reducedMotion?0:ambient%1,active,avatars[id]);text(c,ev.action,p.x+35,p.y+3,11,col,'monospace');if(!active)text(c,'last observed',p.x+35,p.y+18,9,muted);
  agents.push({id,agent:ev.agent||id,target:ev.world_target,x:p.x,y:p.y,action:ev.action});hits.push({id:'agent:'+id,label:ev.agent||id,purpose:ev.action+' · '+r.detail,path:r.path,x:p.x-34,y:p.y-59,w:68,h:86});
 }
 const selected=typeof interaction.selected==='string'?interaction.selected:interaction.selected?.id||interaction.selectedId||interaction.hoveredId||interaction.hover?.id;
 const target=hits.find(h=>h.id===selected);if(target){box(c,target.x-4,target.y-4,target.w+8,target.h+8,8,null,'#fff0be');const xx=Math.min(Math.max(20,target.x),m.bounds.w-450),yy=Math.max(10,target.y-97);box(c,xx,yy,430,81,10,'#07171f','#d7bd84');fitted(c,target.label,xx+14,yy+23,400,15,'#f2e8c8');fitted(c,target.path||target.purpose,xx+14,yy+44,400,11,muted,'monospace');fitted(c,target.purpose,xx+14,yy+65,400,11,'#bfccbf');}
 c.restore();return {title:TITLE,hits,bounds:m.bounds,agents,territories:m.rooms.length+m.machinery.length,files:m.cards.length};
};