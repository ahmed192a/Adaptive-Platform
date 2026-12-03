"""Export a pre-trained masked-message-modeling (MMM) model from PyTorch to the platform.

Writes an ``ap-canids/1`` model file that ``ap-canids`` (crates/ap-canids) loads: the state_dict of
the training script's ``MMM`` module (``enc.*``, ``tok``, ``hc.*``, ``hi.*``), the CAN ID vocabulary,
and golden vectors (windows with the pooled embedding PyTorch computes for them) so the Rust
inference can be checked with ``ap-canids verify``.

Two ways to use it:

1. At the end of a training script (``code/experiments/ssl_can_ids_v3.py`` or ``_v5_road.py`` of
   the SSL repository), with the objects the script already has::

       from export_model import export_mmm
       export_mmm(m, UNIQ, W, ARCH[TAG], f"{OUT}/model_{TAG}_s{SEED}.json",
                  golden=(Xb[:16], Ib[:16]), name=TAG,
                  description=f"pre-trained on ambient traffic, seed {SEED}")

2. From a saved ``state_dict`` (``torch.save(m.state_dict(), "mmm.pt")``) and the training IDs::

       python export_model.py --state mmm.pt --ids ids.json --arch micro --window 20 --out encoder.json

   ``ids.json`` is the list of CAN IDs seen in training (``UNIQ.tolist()``). The golden windows are
   then random inputs: they check the network arithmetic, not the data.

Then fit the scorer on attack-free captures and check it, in Rust::

    ap-canids verify --model encoder.json
    ap-canids fit --model encoder.json --train normal_train.log --val normal_val.log --out model.json
    ap-canids eval --model model.json attack_capture.csv

Requires torch and numpy.
"""

import argparse
import json

import numpy as np
import torch

ARCH = {"base": dict(d=128, heads=8, ff=256, blocks=3), "tiny": dict(d=64, heads=4, ff=128, blocks=2),
        "micro": dict(d=32, heads=2, ff=64, blocks=2)}
NC = 11


@torch.no_grad()
def pooled_embedding(enc, x, ids):
    """The window embedding of the paper: mean over frames after the input and after every layer."""
    enc.eval()
    h = enc.proj(x) + enc.emb(ids) + enc.pe
    hs = [h.mean(1)]
    for layer in enc.layers:
        h = layer(h)
        hs.append(h.mean(1))
    return torch.cat(hs, -1)


def _tensors(state):
    out = {}
    for name, t in state.items():
        t = t.detach().cpu().float()
        out[name] = {"shape": list(t.shape), "data": [float(v) for v in t.reshape(-1).tolist()]}
    return out


def export_state(state, can_ids, window, arch, path, golden_x, golden_ids, name="model", description="",
                 pretrained=True, enc=None):
    """Write the model file from a state_dict. ``enc`` (the module) computes the golden embeddings."""
    if not any(k.startswith("enc.") for k in state):
        state = {f"enc.{k}": v for k, v in state.items()}      # an Enc state_dict without the MMM wrapper
    if enc is None:
        raise ValueError("pass the encoder module to compute golden vectors")
    dev = next(enc.parameters()).device
    x = torch.as_tensor(np.asarray(golden_x, dtype=np.float32), device=dev)
    ids = torch.as_tensor(np.asarray(golden_ids, dtype=np.int64), device=dev)
    emb = pooled_embedding(enc, x, ids).cpu().numpy()
    golden = [{"x": [float(v) for v in xi.reshape(-1)], "ids": [int(v) for v in ii], "embedding": [float(v) for v in ei]}
              for xi, ii, ei in zip(x.cpu().numpy(), ids.cpu().numpy(), emb)]
    doc = {
        "format": "ap-canids/1", "name": name, "pretrained": bool(pretrained), "description": description,
        "window": int(window), "architecture": {k: int(arch[k]) for k in ("d", "heads", "ff", "blocks")},
        "can_ids": [int(v) for v in np.asarray(can_ids).reshape(-1)],
        "tensors": _tensors(state), "golden": golden,
    }
    with open(path, "w") as f:
        json.dump(doc, f, separators=(",", ":"))
    print(f"wrote {path}: {sum(np.prod(t['shape']) for t in doc['tensors'].values()):.0f} values, "
          f"{len(golden)} golden windows, {len(doc['can_ids'])} CAN IDs")


def export_mmm(m, uniq, window, arch, path, golden, name="model", description="", pretrained=True):
    """Export the training script's MMM module ``m`` (or its encoder ``m.enc``)."""
    enc = m.enc if hasattr(m, "enc") else m
    state = m.state_dict()
    gx, gi = golden
    export_state(state, uniq, window, arch, path, gx, gi, name, description, pretrained, enc)


def _build(arch, vocab, window):
    """The training scripts' Enc and MMM classes (identical to ssl_can_ids_v3.py / v5_road.py)."""
    import math
    import torch.nn as nn

    class Enc(nn.Module):
        def __init__(s, d, heads, ff, blocks, drop=0.15):
            super().__init__()
            s.proj = nn.Linear(NC, d); s.emb = nn.Embedding(vocab, d)
            pe = torch.zeros(window, d); pos = torch.arange(window).unsqueeze(1).float()
            div = torch.exp(torch.arange(0, d, 2).float() * (-math.log(10000.0) / d))
            pe[:, 0::2] = torch.sin(pos * div); pe[:, 1::2] = torch.cos(pos * div); s.register_buffer("pe", pe)
            s.layers = nn.ModuleList([nn.TransformerEncoderLayer(d, heads, ff, drop, batch_first=True) for _ in range(blocks)])

    class MMM(nn.Module):
        def __init__(s, a):
            super().__init__(); s.enc = Enc(**a); s.tok = nn.Parameter(torch.zeros(NC))
            s.hc = nn.Linear(a["d"], NC); s.hi = nn.Linear(a["d"], vocab)

    return MMM(arch)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--state", required=True, help="torch.save(m.state_dict()) of the MMM module")
    ap.add_argument("--ids", required=True, help="JSON list of the training CAN IDs")
    ap.add_argument("--arch", default="micro", choices=sorted(ARCH))
    ap.add_argument("--window", type=int, default=20)
    ap.add_argument("--out", required=True)
    ap.add_argument("--name", default=None)
    ap.add_argument("--description", default="")
    a = ap.parse_args()
    ids = json.load(open(a.ids))
    vocab = len(ids) + 2
    m = _build(ARCH[a.arch], vocab, a.window)
    state = torch.load(a.state, map_location="cpu")
    if not any(k.startswith("enc.") for k in state):
        state = {f"enc.{k}": v for k, v in state.items()}
    missing, unexpected = m.load_state_dict(state, strict=False)
    if [k for k in missing if k.startswith("enc.")] or unexpected:
        raise SystemExit(f"state_dict does not fit the {a.arch} architecture: missing {missing}, unexpected {unexpected}")
    # Without the pre-training heads in the file, export the encoder alone (no context scores).
    full = {k: v for k, v in m.state_dict().items() if k.startswith("enc.") or k in state}
    rs = np.random.RandomState(0)
    gx = rs.rand(16, a.window, NC).astype(np.float32)
    gi = rs.randint(0, vocab, size=(16, a.window))
    export_state(full, sorted(ids), a.window, ARCH[a.arch], a.out, gx, gi, a.name or a.arch, a.description, True, m.enc)


if __name__ == "__main__":
    main()
