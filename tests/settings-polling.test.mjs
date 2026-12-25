import test from 'node:test';
import assert from 'node:assert/strict';
import {workspaceFixture} from './helpers/workspace.mjs';

test('parent voice polling follows settings pages, never calls embedding_status, and ignores results after leaving',async t=>{
 const intervals=new Set();
 const f=workspaceFixture(t,{native:true,timers:{setTimeout,clearTimeout,
  setInterval(fn){intervals.add(fn);return fn;},clearInterval(fn){intervals.delete(fn);},
 }});
 f.overrides.models_load=async()=>({llm:null,voice:null,auto_compile:true,revision:'r1'});
 const view=f.mount(f.load('src/workspace/Settings.tsx').default,{onClose(){},onChanged(){},onRestore(){}});
 const reads=()=>f.calls.filter(c=>c.name==='voice_status').length;
 const navigate=async label=>{f.find(view,n=>n.type==='button'&&f.text(n)===label).props.onClick();await f.settle();};
 await f.settle();assert.equal(reads(),0);assert.equal(intervals.size,0);
 await navigate('External access');assert.equal(reads(),0);assert.equal(intervals.size,0);
 await navigate('AI & models');assert.equal(reads(),1);assert.equal(intervals.size,1);
 for(const poll of intervals)poll();await f.settle();assert.equal(reads(),2);
 const Overview=f.load('src/workspace/ModelOverview.tsx').default;
 f.find(view,n=>n.type===Overview).props.onConfigure('voice');await f.settle();
 assert.equal(intervals.size,1);
 for(const poll of intervals)poll();await f.settle();assert.equal(reads(),3);
 await navigate('Data & storage');assert.equal(intervals.size,1);
 let rejectRead;
 f.overrides.voice_status=()=>new Promise((_,reject)=>{rejectRead=reject;});
 for(const poll of intervals)poll();await f.settle();assert.equal(reads(),4);
 await navigate('General');assert.equal(intervals.size,0);
 rejectRead('Late model status failure');await f.settle();
 assert(!f.nodes(view.tree).some(n=>n.props.className==='model-error'));
 await navigate('External access');assert.equal(reads(),4);assert.equal(intervals.size,0);
 f.overrides.voice_status=async()=>({});
 await navigate('AI & models');assert.equal(reads(),5);assert.equal(intervals.size,1);
 assert.equal(f.calls.filter(c=>c.name==='embedding_status').length,0);
 f.unmount(view);assert.equal(intervals.size,0);
});

const modelSettings = { llm: null, voice: { source: 'local' }, auto_compile: true, revision: 'test' };
const settingsProps = { onClose(){}, onChanged(){}, onRestore(){} };
const timers = { setTimeout, clearTimeout, setInterval: () => 1, clearInterval(){} };

test('reloading a failed direct voice settings entry restores the form', async t => {
 const f = workspaceFixture(t, { native: true, timers });
 f.overrides.models_load = async () => { throw 'Could not read settings'; };
 const view = f.mount(f.load('src/workspace/Settings.tsx').default, { ...settingsProps, initialPage: 'voice' });
 await f.settle();
 f.overrides.models_load = async () => modelSettings;
 f.find(view, n => n.type === 'button' && f.text(n) === 'Reload settings').props.onClick();
 await f.settle();
 const capability = f.find(view, n => n.type === f.load('src/workspace/ModelCapability.tsx').default);
 assert.equal(capability.props.kind, 'voice');
 assert.equal(capability.props.draft, modelSettings.voice);
});

test('retry reads failing voice status and clears warning on recovery', async t => {
 const f = workspaceFixture(t, { native: true, timers });
 f.overrides.models_load = async () => modelSettings;
 f.overrides.voice_status = async () => { throw 'Could not read voice'; };
 const view = f.mount(f.load('src/workspace/Settings.tsx').default, { ...settingsProps, initialPage: 'ai' });
 await f.settle();
 assert(f.find(view, n => n.props.text === 'Could not read the voice input status.'));
 f.overrides.voice_status = async () => ({ enabled: true });
 f.find(view, n => n.type === 'button' && f.text(n) === 'Retry reading model status').props.onClick();
 await f.settle();
 assert(!f.nodes(view.tree).some(n => n.props.text === 'Could not read the voice input status.'));
 assert.equal(f.calls.filter(call => call.name === 'voice_status').length, 2);
});

test('local search cache rebuild shows progress and failure in the dialog, then invalidates search after retry', async t => {
 const invalidations = [];
 const f = workspaceFixture(t, { native: true, timers, modules: {
   './resources': { invalidateResources: async changes => invalidations.push(...structuredClone(changes)) },
 } });
 f.overrides.models_load = async () => modelSettings;
 let failRepair;
 f.overrides.library_rebuild = () => new Promise((_, reject) => { failRepair = reject; });
 const view = f.mount(f.load('src/workspace/Settings.tsx').default, { ...settingsProps, initialPage: 'data' });
 const button = label => f.find(view, n => n.type === 'button' && f.text(n) === label);
 const dialog = () => f.find(view, n => n.props.title === 'Rebuild local search cache?');
 await f.settle();
 button('Repair').props.onClick(); await f.settle();
 button('Start rebuild').props.onClick(); await f.settle();
 assert(f.text(dialog()).includes('Rebuilding local search cache…'));
 failRepair('Repair could not finish'); await f.settle();
 assert(f.nodes(dialog()).some(n => n.props.text === 'Repair could not finish'));
 assert.deepEqual(invalidations, []);
 f.overrides.library_rebuild = async () => {};
 button('Retry').props.onClick(); await f.settle();
 assert(!f.nodes(view.tree).some(n => n.props.title === 'Rebuild local search cache?'));
 assert(f.text(view.tree).includes('Local search cache rebuilt.'));
 assert.deepEqual(invalidations, [{ domain: 'search' }]);
});
