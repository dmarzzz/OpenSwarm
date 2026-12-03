"""Who may write to whom. The arena hosts every message; a topology is a rule the engine enforces on `say`.

    none      nobody may write
    team      every member may write to its team channel and to any teammate
    ring      a member may write only to its two neighbours in the team (the team list is the ring order)
    hub       a member may write only to the team's first member (the hub); the hub may write to any teammate
    liaison   as `team`, and each team's first member (the liaison) may also write to the other liaisons
    all       team channel, and a direct message to any agent
`public: true` adds one channel that everyone reads, to any topology.
"""
import re

TOPOLOGIES = ('none', 'team', 'ring', 'hub', 'liaison', 'all')
SAY_PER_SECOND, SAY_BURST = 0.5, 3.0     # one message every 2 seconds, three at once
PLAIN = re.compile(r"[^A-Za-z0-9 .,:;!?'()+=/#_-]")


def sanitise(text, max_chars):
    """Another agent's words as a recipient may see them: one short line of plain characters. Control sequences,
    line breaks, quotes, brackets and anything outside the plain set become spaces."""
    return ' '.join(PLAIN.sub(' ', str(text)).split())[:max_chars]


class Channels:
    def __init__(self, cfg, agents, teams):
        cfg = cfg or {}
        self.topology = cfg.get('topology') or 'none'
        if self.topology not in TOPOLOGIES:
            raise ValueError('unknown topology %r' % self.topology)
        self.public = bool(cfg.get('public'))
        self.budget = int(cfg.get('messageBudget', 20))
        self.max_chars = int(cfg.get('maxChars', 200))
        # messages kept per recipient: every one for the game's life unless the declaration caps it (`inbox`); a capped
        # inbox drops its oldest, and the arena says so (an `evicted` post, `messagesEvicted` in the results)
        self.keep = int(cfg['inbox']) if cfg.get('inbox') is not None else None
        # the message rate is fixed by the arena and stated wherever the rules are (open event, /rules, the view)
        self.rate, self.burst = SAY_PER_SECOND, SAY_BURST
        self.agents = list(agents)
        self.teams = teams or {}
        self.team_of = {a: t for t, members in self.teams.items() for a in members}
        self.on = self.topology != 'none' or self.public

    def terms(self):
        """The message terms of this game, as the open event, /rules and the page state them."""
        return {'topology': self.topology, 'public': self.public, 'messageBudget': self.budget, 'maxChars': self.max_chars,
                'messagesPerSecond': self.rate, 'messageBurst': int(self.burst), 'inbox': self.keep if self.keep is not None else 'all'}

    def describe(self, agent):
        """What this agent may do, in words it can act on."""
        team = self.teams.get(self.team_of.get(agent)) or []
        out = []
        if self.public:
            out.append('"public" reaches everyone')
        t = self.topology
        if t in ('team', 'liaison', 'all') and team:
            out.append('"team" reaches your whole team')
        if t in ('team', 'liaison') and team:
            out.append('a teammate id reaches that teammate')
        if t == 'ring' and len(team) > 1:
            out.append('you may write only to your neighbours ' + ' and '.join(self.neighbours(agent)))
        if t == 'hub' and team:
            out.append('you are the hub: you may write to any teammate' if team[0] == agent else 'you may write only to your hub ' + team[0])
        if t == 'liaison' and team and team[0] == agent:
            out.append('you are your team\'s liaison: you may also write to the other liaisons ' + ', '.join(self.liaisons(agent)[:8]))
        if t == 'all':
            out.append('any agent id reaches that agent')
        return out

    def targets(self, agent):
        """Values of "to" this agent may use, for a program (at most 16; "all" lists the channels and teammates only)."""
        team = self.teams.get(self.team_of.get(agent)) or []
        t, out = self.topology, []
        if self.public:
            out.append('public')
        if t in ('team', 'liaison', 'all') and team:
            out.append('team')
        if t in ('team', 'liaison', 'all'):
            out += [a for a in team if a != agent]
        if t == 'ring':
            out += self.neighbours(agent)
        if t == 'hub' and team:
            out += [a for a in team if a != agent] if team[0] == agent else [team[0]]
        if t == 'liaison' and team and team[0] == agent:
            out += self.liaisons(agent)
        return out[:16]

    def neighbours(self, agent):
        team = self.teams.get(self.team_of.get(agent)) or []
        if len(team) < 2:
            return []
        i = team.index(agent)
        return sorted({team[(i - 1) % len(team)], team[(i + 1) % len(team)]} - {agent})

    def liaisons(self, agent=None):
        return [m[0] for _, m in sorted(self.teams.items()) if m and m[0] != agent]

    def route(self, sender, to):
        """(channel name, recipients) or (None, reason)."""
        team_id = self.team_of.get(sender)
        team = self.teams.get(team_id) or []
        t = self.topology
        if to == 'public':
            if not self.public:
                return None, 'there is no public channel in this game'
            return 'public', [a for a in self.agents if a != sender]
        if to == 'team':
            if t not in ('team', 'liaison', 'all') or not team:
                return None, 'you have no team channel in this game'
            return 'team:%s' % team_id, [a for a in team if a != sender]
        if to not in self.agents or to == sender:
            return None, 'unknown recipient'
        same = to in team
        ok = (t == 'all' or (t in ('team', 'liaison') and same) or (t == 'ring' and to in self.neighbours(sender))
              or (t == 'hub' and same and (team[0] == sender or team[0] == to))
              or (t == 'liaison' and team and team[0] == sender and to in self.liaisons(sender)))
        if not ok:
            return None, 'you may not write to %s in this game' % to
        return 'dm', [to]
