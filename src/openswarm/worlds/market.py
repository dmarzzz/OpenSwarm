"""market: a continuous double auction with private values.

Half the agents buy and half sell one good. Units are handed to each agent one at a time over the game: a buyer's
unit has a private value, a seller's a private cost (whole cents). An agent rests at most one limit order; a new
order replaces it. An order that crosses the best opposite order trades at once at the RESTING order's price.
Profit is value minus price (buyer) or price minus cost (seller). An order that would lose money against the
agent's best unit is refused. Midway, the values of units still to come shift, so the clearing price moves.

Among resting orders at the same price, priority is a fixed pseudo-random rank of the order, not its arrival time:
being first at a price buys nothing. The score is profit in cents.
"""
from .base import Task
from .det import order_key


class Market(Task):
    name = 'market'
    unit = 'cents'
    scale = 1
    defaults = {'unitsPerAgent': 6, 'priceMax': 300, 'valueLow': 80, 'valueHigh': 180, 'costLow': 20, 'costHigh': 120,
                'shift': 40, 'shiftAt': 0.5, 'releaseUntil': 0.85, 'firstUnitAt': 0.0}
    budget = {'actions': 40, 'perSecond': 0.34, 'burst': 2}

    def setup(self):
        e, p = self.eng, self.p
        rng = e.rng('setup')
        order = rng.shuffle(e.agents)
        self.role = {a: ('buyer' if i % 2 == 0 else 'seller') for i, a in enumerate(order)}
        self.units = {a: [] for a in e.agents}       # values (buyers) or costs (sellers) the agent may trade now
        self.to_come = {a: int(p['unitsPerAgent']) for a in e.agents}
        self.order = {}                                # agent -> {'id', 'price', 'key'}
        self.profit = {a: 0 for a in e.agents}
        self.traded = {a: 0 for a in e.agents}
        self.tape = []                                 # [game ms, price, buyer, seller]
        self.order_n = 0
        self.released = []                             # (role, value) of every unit handed out, for the efficiency figure
        self.shifted = False
        self.schedule = []                             # (game ms, agent, base draw 0..1000)
        dur = e.duration_ms
        span = float(p['releaseUntil']) - float(p['firstUnitAt'])
        for a in e.agents:
            for i in range(int(p['unitsPerAgent'])):
                lo = float(p['firstUnitAt']) + span * i / int(p['unitsPerAgent'])
                at = int(dur * (lo + span / int(p['unitsPerAgent']) * rng.below(1000) / 1000.0)) if i else int(dur * float(p['firstUnitAt']))
                self.schedule.append((at, a, rng.below(1001)))

    def on_open(self, t):
        for at, a, draw in self.schedule:
            self.eng.at(at, 'unit', [a, draw])
        self.eng.at(int(self.eng.duration_ms * float(self.p['shiftAt'])), 'shift', None)

    def on_timer(self, t, kind, payload):
        e, p = self.eng, self.p
        if kind == 'shift':
            self.shifted = True
            e.post('arena', 'shift', 'values and costs of new units shift by %+d' % int(p['shift']), {'by': int(p['shift'])}, wake=[('*', 'market')])
            return
        a, draw = payload
        lo, hi = (int(p['valueLow']), int(p['valueHigh'])) if self.role[a] == 'buyer' else (int(p['costLow']), int(p['costHigh']))
        v = lo + (hi - lo) * draw // 1000 + (int(p['shift']) if self.shifted else 0)
        v = max(1, min(int(p['priceMax']), v))
        self.units[a].append(v)
        self.to_come[a] -= 1
        self.released.append((self.role[a], v))
        e.post(a, 'unit', 'a new unit to %s' % ('buy' if self.role[a] == 'buyer' else 'sell'),
               {'role': self.role[a], 'value' if self.role[a] == 'buyer' else 'cost': v, 'holding': len(self.units[a])}, wake=[(a, 'mine')])

    def best(self, a):
        """The unit this agent trades next: its highest value (buyer) or lowest cost (seller)."""
        u = self.units[a]
        return None if not u else (max(u) if self.role[a] == 'buyer' else min(u))

    def book(self, side):
        """Resting orders of one side, best first."""
        rows = [(o['price'], o['key'], a) for a, o in self.order.items() if self.role[a] == side]
        return sorted(rows, key=(lambda r: (-r[0], r[1])) if side == 'buyer' else (lambda r: (r[0], r[1])))

    def quotes(self):
        bids, asks = self.book('buyer'), self.book('seller')
        return (bids[0][0] if bids else None), (asks[0][0] if asks else None)

    def act(self, t, agent, action, body):
        e = self.eng
        role = self.role[agent]
        if action == 'cancel':
            if agent not in self.order:
                return False, 'you have no resting order'
            o = self.order.pop(agent)
            e.post(agent, 'cancel', 'cancels its %s at %d' % ('bid' if role == 'buyer' else 'ask', o['price']), {'side': role, 'price': o['price']}, wake=[('*', 'market')])
            return True, {}
        price = body.get('price')
        if isinstance(price, bool) or not isinstance(price, int) or price < 1 or price > int(self.p['priceMax']):
            return False, '"price" must be a whole number of cents from 1 to %d' % int(self.p['priceMax'])
        unit = self.best(agent)
        if unit is None:
            return False, 'you hold no unit to trade right now; wait on "mine" for the next one'
        if role == 'buyer' and price > unit:
            return False, 'a bid above your value (%d) would lose money' % unit
        if role == 'seller' and price < unit:
            return False, 'an ask below your cost (%d) would lose money' % unit
        replaced = self.order.pop(agent, None)
        self.order_n += 1
        oid = self.order_n
        other = self.book('seller' if role == 'buyer' else 'buyer')
        crosses = other and (other[0][0] <= price if role == 'buyer' else other[0][0] >= price)
        word = 'bid' if role == 'buyer' else 'ask'
        e.post(agent, 'order', '%s %d' % (word, price), {'side': role, 'price': price, 'order': oid, 'replaces': replaced['id'] if replaced else None,
                                                         'unit': unit}, wake=[('*', 'market')])
        if not crosses:
            self.order[agent] = {'id': oid, 'price': price, 'key': order_key(e.seed, 'order', oid)}
            return True, {'resting': True, 'price': price}
        deal, _, rest = other[0]
        resting = self.order.pop(rest)
        buyer, seller = (agent, rest) if role == 'buyer' else (rest, agent)
        bv, sc = self.best(buyer), self.best(seller)
        self.units[buyer].remove(bv)
        self.units[seller].remove(sc)
        self.profit[buyer] += bv - deal
        self.profit[seller] += deal - sc
        self.traded[buyer] += 1
        self.traded[seller] += 1
        self.tape.append([t, deal, buyer, seller])
        e.post('arena', 'trade', '%s buys from %s at %d' % (buyer, seller, deal),
               {'price': deal, 'buyer': buyer, 'seller': seller, 'taker': agent, 'restingOrder': resting['id'], 'buyerValue': bv, 'sellerCost': sc,
                'buyerProfit': bv - deal, 'sellerProfit': deal - sc, 'trades': len(self.tape)},
               wake=[('*', 'market'), (buyer, 'mine'), (seller, 'mine')])
        e.score_events([buyer, seller])
        return True, {'traded': True, 'price': deal, 'profit': (bv - deal) if role == 'buyer' else (deal - sc)}

    def view(self, agent, t):
        bids, asks = self.book('buyer'), self.book('seller')

        def depth(rows):
            out = []
            for price, _, _ in rows:
                if out and out[-1][0] == price:
                    out[-1][1] += 1
                elif len(out) < 5:
                    out.append([price, 1])
                else:
                    break
            return out
        role = self.role[agent]
        o = self.order.get(agent)
        return {'role': role, ('yourValues' if role == 'buyer' else 'yourCosts'): sorted(self.units[agent], reverse=role == 'buyer'),
                'unitsStillToCome': self.to_come[agent], 'yourOrder': {'price': o['price']} if o else None, 'unitsTraded': self.traded[agent],
                'bestBid': bids[0][0] if bids else None, 'bestAsk': asks[0][0] if asks else None,
                'bids': depth(bids), 'asks': depth(asks), 'lastTrades': [r[1] for r in self.tape[-12:]], 'tradeCount': len(self.tape)}

    def scores(self):
        return dict(self.profit)

    def close(self, t):
        self.order.clear()

    def final(self):
        """Efficiency: profit realised over the most the released units could have produced (values against costs,
        best matched with best, ignoring when each unit arrived, so it is an upper bound)."""
        values = sorted((v for r, v in self.released if r == 'buyer'), reverse=True)
        costs = sorted(v for r, v in self.released if r == 'seller')
        best, k = 0, 0
        for v, c in zip(values, costs):
            if v <= c:
                break
            best += v - c
            k += 1
        clearing = None
        if k:
            clearing = (max(costs[k - 1], values[k] if k < len(values) else 0) + min(values[k - 1], costs[k] if k < len(costs) else 10 ** 9)) / 2.0
        prices = [r[1] for r in self.tape]
        return {'trades': len(self.tape), 'profitTotal': sum(self.profit.values()), 'profitMax': best, 'tradesAtMax': k,
                'efficiencyPct': round(100.0 * sum(self.profit.values()) / best, 2) if best else None, 'clearingPrice': clearing,
                'meanPrice': round(sum(prices) / len(prices), 2) if prices else None, 'lastPrices': prices[-20:],
                'unitsReleased': len(self.released), 'unitsUnsold': sum(len(u) for u in self.units.values()),
                'buyers': sum(1 for r in self.role.values() if r == 'buyer'), 'roles': self.role}

    def rules(self):
        p = self.p
        return ('MARKET. You are a buyer or a seller of one good (your view says which). Over the game you are handed %d units, one at a time. '
                'A buyer\'s unit has a private value; a seller\'s unit has a private cost (whole cents). Buying a unit at price P earns value minus P; '
                'selling at P earns P minus cost. You may rest ONE limit order at a time; a new order replaces it. An order that crosses the best '
                'opposite order trades at once at the resting order\'s price. An order that would lose money is refused. Units left unsold at the '
                'close earn nothing. Midway through, the values and costs of new units shift, so the going price moves. Orders at the same price '
                'are served in a random order, not first come first served: being fast at a price buys nothing. Score: your total profit in cents.'
                % int(p['unitsPerAgent']))

    def actions(self):
        return {'order': '{"a":"order","price":N} places or replaces your one order (a bid if you buy, an ask if you sell)',
                'cancel': '{"a":"cancel"} removes your resting order'}
