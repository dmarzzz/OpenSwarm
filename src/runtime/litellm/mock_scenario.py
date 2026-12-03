"""Fixed mock-provider outputs for exercising actual guest tools; no host execution.

The supplied JavaScript runs only inside the admitted Nanocodex guest. Results
and scores must be established independently from the authoritative world log.
"""

DISCOVERY = 'openswarm_market_discovery'
ORDER = 'openswarm_market_order'
MARKET_PROGRAM = """const find = suffix => {
  const matches = ALL_TOOLS.filter(t => t.name.endsWith(suffix));
  if (matches.length !== 1) throw Error('ambiguous or unavailable world tool');
  return matches[0].name;
};
const viewResult = await tools[find('world_view')]({});
if (viewResult.isError) throw Error('world view failed');
const view = viewResult.structuredContent;
if (!view || view.state !== 'open') throw Error('world is not open');
const units = view.role === 'buyer' ? view.yourValues : view.yourCosts;
if (!Array.isArray(units) || !units.length) throw Error('no tradeable unit');
const action = {a: 'order', price: units[0]};
const result = await tools[find('world_act')]({action});
if (result.isError || !result.structuredContent?.ok) throw Error('world action refused');
text({mockScenario: 'market-v1', observation: view, action, result});"""


def item_for(body):
    """Return one of three bounded rounds, driven by the client transcript."""
    inputs = body.get('input')
    if not isinstance(inputs, list):
        raise ValueError('market scenario requires a native inline transcript')
    outputs = {item.get('call_id'): item.get('type') for item in inputs if isinstance(item, dict)}
    if outputs.get(ORDER) == 'custom_tool_call_output':
        return {'id': 'msg_market_finished', 'type': 'message', 'status': 'completed',
                'role': 'assistant', 'content': [{'type': 'output_text',
                    'text': 'Mock market tool sequence finished.', 'annotations': []}]}
    if outputs.get(DISCOVERY) == 'tool_search_output':
        return {'id': 'ctc_market_order', 'type': 'custom_tool_call', 'status': 'completed',
                'call_id': ORDER, 'name': 'exec', 'input': MARKET_PROGRAM}
    return {'id': 'tsc_market_discovery', 'type': 'tool_search_call', 'status': 'completed',
            'call_id': DISCOVERY, 'execution': 'client',
            'arguments': {'query': 'world world_view world_act', 'limit': 8}}
