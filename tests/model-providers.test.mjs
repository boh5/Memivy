import test from 'node:test';
import assert from 'node:assert/strict';
import {workspaceFixture} from './helpers/workspace.mjs';

test('changing provider clears the key and connection proof and uses the correct default URL', async t=>{
 const f=workspaceFixture(t,{native:true});
 const {emptyBinding,providerUrls}=f.load('src/workspace/modelTypes.ts');
 const binding={...emptyBinding(),source:'service',base_url:providerUrls.openai_compatible,model:'custom-model',has_key:true,api_key:'private-fixture-key'};
 const models={revision:'r1',llm:binding,voice:emptyBinding(),auto_compile:true};
 let view;
 const props={kind:'llm',models,draft:binding,voice:null,onBusy(){},onSaved(){},onRefresh:async()=>{},setDraft(draft){props.draft=draft;f.render(view,props)}};
 view=f.mount(f.load('src/workspace/ModelCapability.tsx').default,props);await f.settle();
 const button=text=>f.find(view,n=>n.type==='button'&&f.text(n)===text);
 f.overrides.models_test=async()=>({token:null,binding:{...binding,api_key:undefined},message:'model_test_agent',message_params:{}});
 button('Test connection').props.onClick();await f.settle();
 assert.equal(button('Save settings').props.disabled,false);
 const select=f.find(view,n=>n.type==='select'&&n.props['aria-label']==='Provider');
 select.props.onChange({target:{value:'gemini'}});await f.settle();
 assert.equal(props.draft.provider,'gemini');
 assert.equal(props.draft.base_url,'https://generativelanguage.googleapis.com');
 assert.equal(props.draft.api_key,'');
 assert.equal(props.draft.has_key,false);
 assert.equal(button('Save settings').props.disabled,false);
 assert.equal(f.calls.filter(c=>c.name==='models_apply').length,0);
});

for(const configured of [false,true])test(`assistant saves without a connection test when configured=${configured}`,async t=>{
 const f=workspaceFixture(t,{native:true});
 const {emptyBinding}=f.load('src/workspace/modelTypes.ts');
 const binding={...emptyBinding(),source:'service',base_url:'https://example.com/v1',model:'new-model',api_key:'fixture-key'};
 const models={revision:'r1',llm:configured?{...binding,model:'old-model'}:null,voice:emptyBinding(),auto_compile:true};
 let view,saved;
 const props={kind:'llm',models,draft:binding,voice:null,onBusy(){},onSaved(value){saved=value},onRefresh:async()=>{},setDraft(draft){props.draft=draft;f.render(view,props)}};
 view=f.mount(f.load('src/workspace/ModelCapability.tsx').default,props);await f.settle();
 const button=text=>f.find(view,n=>n.type==='button'&&f.text(n)===text);
 assert(!f.text(view.tree).includes('Disable AI assistant'));
 assert.equal(button('Save settings').props.disabled,false);
 f.overrides.models_apply=async args=>{assert.equal(args.token,null);assert.equal(args.binding.model,'new-model');return {...models,llm:binding}};
 button('Save settings').props.onClick();await f.settle();
 assert.equal(saved.llm.model,'new-model');
 assert.equal(f.calls.filter(c=>c.name==='models_test').length,0);
 f.overrides.models_test=async()=>{throw new Error('model_test_failed')};
 button('Test connection').props.onClick();await f.settle();
 assert.equal(button('Save settings').props.disabled,false);
});

test('Local CLI mode auto-detects CLIs, picks models, clears stale model on CLI switch, preserves API draft, and handles auth hints and disable',async t=>{
 const f=workspaceFixture(t,{native:true});
 const {emptyBinding}=f.load('src/workspace/modelTypes.ts');
 const apiBinding={...emptyBinding(),source:'service',base_url:'https://custom.example/v1',model:'my-model',api_key:'secret-draft'};
 const models={revision:'r1',llm:apiBinding,voice:emptyBinding(),auto_compile:true};
 f.overrides.cli_detect=async()=>[
  {agent:'codex',name:'Codex CLI',executable:'codex',binary_path:'/Users/test/.local/bin/codex',version:'0.172.0',login_command:'codex login',auth_status:'authenticated',models:[{id:'gpt-6-luna',label:'GPT-6-Luna',detail:'gpt-6-luna'}]},
  {agent:'agy',name:'Antigravity CLI (agy)',executable:'agy',binary_path:'/Users/test/.local/bin/agy',version:'1.6.4',login_command:'agy login',auth_status:'login_required',models:[]},
  {agent:'claude',name:'Claude Code',executable:'claude',binary_path:null,version:null,login_command:'claude',auth_status:'unknown',models:[]},
  {agent:'gemini',name:'Gemini CLI',executable:'gemini',binary_path:null,version:null,login_command:'gemini',auth_status:'unknown',models:[]},
 ];
 let view,applied=null,saved=null;
 const props={kind:'llm',models,draft:apiBinding,voice:null,onBusy(){},onModels(){},onSaved(v){saved=v},onRefresh:async()=>{},setDraft(draft){props.draft=draft;f.render(view,props)}};
 view=f.mount(f.load('src/workspace/ModelCapability.tsx').default,props);await f.settle();
 const findBtn=text=>f.find(view,n=>n.type==='button'&&f.text(n).includes(text));
 // Switch to Local CLI: picks first authenticated CLI (codex), shows synced models, and flips autoCompile off.
 findBtn('Local CLI').props.onClick();await f.settle();
 assert.equal(props.draft.source,'cli');
 assert.equal(props.draft.cli_agent,'codex');
 assert(f.text(view.tree).includes('Ready'));
 assert(f.text(view.tree).includes('v0.172.0'));
 assert(f.text(view.tree).includes('Synced from CLI'));
 // Pick a synced model from the primary model dropdown and set reasoning effort to low.
 const modelSelect=()=>f.find(view,n=>n.type==='select'&&n.props['aria-label']==='Model');
 modelSelect().props.onChange({target:{value:'gpt-6-luna'}});await f.settle();
 assert.equal(props.draft.cli_model,'gpt-6-luna');
 const effortRadio=val=>f.find(view,n=>n.type==='input'&&n.props.name==='cli-reasoning-effort'&&n.props.value===val);
 effortRadio('low').props.onChange();await f.settle();
 assert.equal(props.draft.cli_reasoning_effort,'low');
 // Switch to Gemini -> hides effort controls and clears cli_reasoning_effort; switching back restores it.
 findBtn('Gemini CLI').props.onClick();await f.settle();
 assert.equal(props.draft.cli_reasoning_effort,null);
 assert(!f.text(view.tree).includes('Reasoning effort'));
 // Switch to AGY -> restores effort preference, clears stale codex model slug, and proactively shows `agy login` hint.
 findBtn('Antigravity CLI (agy)').props.onClick();await f.settle();
 assert.equal(props.draft.cli_agent,'agy');
 assert.equal(props.draft.cli_model,null);
 assert.equal(props.draft.cli_reasoning_effort,'low');
 assert(f.text(view.tree).includes('agy login'));
 // Pick Custom model ID and type a custom AGY model slug.
 modelSelect().props.onChange({target:{value:'__custom__'}});await f.settle();
 const customInput=f.find(view,n=>n.type==='input'&&n.props.id==='cli-model-select');
 customInput.props.onChange({target:{value:'gemini-4-neon-xhigh'}});await f.settle();
 assert.equal(props.draft.cli_model,'gemini-4-neon-xhigh');
 // Switching back to Codex restores its previous session pick cleanly.
 findBtn('Codex CLI').props.onClick();await f.settle();
 assert.equal(props.draft.cli_model,'gpt-6-luna');
 findBtn('Antigravity CLI (agy)').props.onClick();await f.settle();
 assert.equal(props.draft.cli_model,'gemini-4-neon-xhigh');
 // Switching back to Online API preserves custom API draft untouched.
 findBtn('Online API').props.onClick();await f.settle();
 assert.equal(props.draft.base_url,'https://custom.example/v1');
 assert.equal(props.draft.model,'my-model');
 assert.equal(props.draft.api_key,'secret-draft');
 // Back to Local CLI and save -> sends cli_model, cli_reasoning_effort, and autoCompile: false.
 findBtn('Local CLI').props.onClick();await f.settle();
 f.overrides.models_apply=async args=>{applied=args;return {...models,llm:args.binding,auto_compile:args.autoCompile};};
 findBtn('Save settings').props.onClick();await f.settle();
 assert.equal(applied.binding.source,'cli');
 assert.equal(applied.binding.cli_agent,'agy');
 assert.equal(applied.binding.cli_model,'gemini-4-neon-xhigh');
 assert.equal(applied.binding.cli_reasoning_effort,'low');
 assert.equal(applied.autoCompile,false);
 assert.equal(saved.auto_compile,false);
 // Turn off AI assistant sends clearBinding: true.
 f.overrides.models_apply=async args=>{applied=args;return {...models,llm:null};};
 findBtn('Turn off AI assistant').props.onClick();await f.settle();
 assert.equal(applied.binding,null);
 assert.equal(applied.clearBinding,true);
});
