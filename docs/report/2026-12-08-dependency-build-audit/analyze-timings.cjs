// Static JSON extraction only: never evaluate HTML JavaScript. Run from Workdir root.
const fs=require('fs'),path=require('path'),crypto=require('crypto');
const out=__dirname, input='target/cargo-timings/cargo-timing.html';
const bytes=fs.readFileSync(input),s=bytes.toString(),st=fs.statSync(input);
const write=(n,x)=>fs.writeFileSync(path.join(out,n),JSON.stringify(x,null,2)+'\n');
function arr(key){const m=new RegExp('(?:const|let|var) '+key+'\\s*=\\s*').exec(s); if(!m)throw Error(key);const end=s.indexOf('\n];',m.index);return JSON.parse(s.slice(m.index+m[0].length,end+2));}
function text(x){return x.replace(/<br\s*\/?>/g,'; ').replace(/<[^>]*>/g,'').replace(/&quot;/g,'"').replace(/&amp;/g,'&').trim();}
const summary={};const table=s.match(/<table class="my-table summary-table">([\s\S]*?)<\/table>/)[1];
for(const m of table.matchAll(/<tr>\s*<td>(.*?)<\/td><td>([\s\S]*?)<\/td>\s*<\/tr>/g))summary[text(m[1])]=text(m[2]);
const units=arr('UNIT_DATA'),conc=arr('CONCURRENCY_DATA');
const wall=parseFloat(summary['Total time:']);
const byId=new Map(units.map(u=>[u.i,u])); const incoming=new Map();const edges=[];
for(const u of units)for(const kind of ['unblocked_units','unblocked_rmeta_units'])for(const v of u[kind]||[]){
 const frontend=u.sections?.find(x=>x[0]==='frontend')?.[1]?.end;
 const offset=kind==='unblocked_rmeta_units'?(frontend??u.duration):u.duration;
 const edge={from:u.i,to:v,kind,release_offset:offset,release_time:u.start+offset,gap:byId.has(v)?byId.get(v).start-u.start-offset:null,rmeta_release_measured:kind==='unblocked_rmeta_units'?frontend!==undefined:null};edges.push(edge);if(!incoming.has(v))incoming.set(v,[]);incoming.get(v).push(edge);
}
// Observed unblock DAG only; rmeta edges charge frontend time, not whole codegen time.
const score=new Map(),prev=new Map();
for(const u of [...units].sort((a,b)=>a.start-b.start||a.i-b.i)){
 let best=0,be=null;for(const e of incoming.get(u.i)||[]){if(score.has(e.from)&&e.gap>=-0.06){const x=score.get(e.from)+e.release_offset;if(x>best){best=x;be=e;}}}
 score.set(u.i,best);prev.set(u.i,be);
}
const terminal=[...units].sort((a,b)=>(b.start+b.duration)-(a.start+a.duration))[0];
const bestTerminal=[...units].sort((a,b)=>(score.get(b.i)+b.duration)-(score.get(a.i)+a.duration))[0];
function chain(u){const a=[];let current=u, seen=new Set();while(current&&!seen.has(current.i)){seen.add(current.i);const e=prev.get(current.i);a.unshift({i:current.i,name:current.name,version:current.version,target:current.target,start:current.start,duration:current.duration,incoming:e});current=e?byId.get(e.from):null;}return a;}
const rows=units.map(u=>({...u,end:u.start+u.duration,category:u.target.includes('run-custom-build')||u.target.includes('(run)')?'build-script-run':u.target.includes('build-script')?'build-script-compile':u.target.includes('(test)')||u.mode==='test'?'test':u.target.includes('"test"')?'test':u.target.includes('"example"')?'example':u.target.includes('"bin"')?'bin':'lib-or-proc-macro',section_seconds:u.sections?Object.fromEntries(u.sections.map(([k,v])=>[k,v.end-v.start])):null}));
write('timing-units.json',rows);write('timing-concurrency.json',conc);write('timing-unblock-edges.json',edges);
const csv=(v)=>'"'+String(v??'').replaceAll('"','""')+'"';
const keys=['i','name','version','mode','target','features','start','duration','end','category','section_seconds','unblocked_units','unblocked_rmeta_units'];
fs.writeFileSync(path.join(out,'timing-units.csv'),keys.join(',')+'\n'+rows.map(u=>keys.map(k=>csv(typeof u[k]==='object'?JSON.stringify(u[k]):u[k])).join(',')).join('\n')+'\n');
const categories={};for(const u of rows){const c=categories[u.category]??={units:0,unit_seconds:0};c.units++;c.unit_seconds+=u.duration;}
const sections={};for(const u of rows)for(const [k,v]of Object.entries(u.section_seconds||{})){const o=sections[k]??={units:0,seconds:0};o.units++;o.seconds+=v;}
const integrate={active_unit_seconds:0,waiting_unit_seconds:0,inactive_unit_seconds:0,seconds_active_lt_4:0,seconds_active_eq_1:0,seconds_waiting_gt_0:0};
for(let i=0;i<conc.length;i++){const c=conc[i],dt=Math.max(0,Math.min(wall,conc[i+1]?.t??wall)-c.t);for(const key of ['active','waiting','inactive'])integrate[key+'_unit_seconds']+=c[key]*dt;if(c.active<4)integrate.seconds_active_lt_4+=dt;if(c.active===1)integrate.seconds_active_eq_1+=dt;if(c.waiting>0)integrate.seconds_waiting_gt_0+=dt;}
const histogram={};for(const u of units)histogram[u.target]=(histogram[u.target]||0)+1;
const result={input,size:st.size,mtime:st.mtime.toISOString(),birthtime:st.birthtime.toISOString(),ctime:st.ctime.toISOString(),nlink:st.nlink,sha256:crypto.createHash('sha256').update(bytes).digest('hex'),html_summary:summary,source_identity:'unknown: no commit/tree/dirty fingerprint in HTML',html_closed:s.trimEnd().endsWith('</html>'),html_error_elements:[...s.matchAll(/<[^>]*class="error-text"[^>]*>([\s\S]*?)<\/[^>]+>/g)].map(m=>text(m[1])),data_lines:Object.fromEntries(['UNIT_DATA','CONCURRENCY_DATA'].map(k=>[k,s.slice(0,s.indexOf('const '+k)).split('\n').length])),units:units.length,unique_name_versions:new Set(units.map(u=>u.name+'@'+u.version)).size,wall_seconds:wall,unit_seconds:units.reduce((a,u)=>a+u.duration,0),categories,sections,sections_missing:units.filter(u=>!u.sections).length,concurrency_samples:conc.length,concurrency_integrated_left_step:integrate,avg_active:integrate.active_unit_seconds/wall,max_active:Math.max(...conc.map(c=>c.active)),max_waiting:Math.max(...conc.map(c=>c.waiting)),last_concurrency:conc.at(-1),first_unit_start:Math.min(...units.map(u=>u.start)),last_unit_end:terminal.start+terminal.duration,terminal,terminal_observed_chain:chain(terminal),longest_observed_release_chain_seconds:score.get(bestTerminal.i)+bestTerminal.duration,longest_observed_release_chain:chain(bestTerminal),edge_count:edges.length,missing_edge_endpoints:edges.filter(e=>!byId.has(e.to)).length,negative_gap_edges:edges.filter(e=>e.gap<-.06),top_units:[...rows].sort((a,b)=>b.duration-a.duration).slice(0,30),target_histogram:histogram,limitations:['mode is literally todo in input, not a meaningful compile mode','unblocked edges are observed scheduling release edges, not a complete dependency graph','rmeta/frontend offsets and timings rounded to 0.01s; not an exact counterfactual critical path','integrals use left-step samples; unit seconds are elapsed spans, not CPU seconds or independently removable walltime','HTML closing and counts support structural completion, not original cargo exit code/test execution proof']};
write('timing-summary.json',result);console.log(JSON.stringify({...result,html_summary:{...summary,'Targets:':'see file'},top_units:result.top_units.slice(0,10),terminal_observed_chain:result.terminal_observed_chain,longest_observed_release_chain:result.longest_observed_release_chain,target_histogram:undefined,negative_gap_edges:result.negative_gap_edges.length},null,2));
