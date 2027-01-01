#!/usr/bin/env python3
"""Generate the checked-in court-registry seed (Phase A).

Reads the upstream assets (HC court/bench codes + per-bench case-type
dropdown CSV, tribunal structure) and writes
crates/server/src/court_registry_seed.json, which the server embeds.
Re-run after upstream changes; the output is committed, so the server
never reads these paths at runtime.

Corrections over the raw assets (design doc, 2027-01-01):
  GSTAT  Principal Bench + 31 state benches (structure file is stale)
  NCLT   16 benches (Principal + New Delhi counted separately)
  DRT    39 instances across 25 cities (multi-instance cities expanded)
Benches/courts whose live status is not verified carry
live_status=partial|not_live instead of pretending to be live.
CNR prefixes are only seeded where verified (SCIN, DLHC, UPHC, MHAU);
the rest stay empty rather than guessed.
"""
import argparse
import csv
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HC_PORTAL = "https://hcservices.ecourts.gov.in/"

FAMILIES = [
    {"code": "supreme_court", "name": "Supreme Court", "sort": 1},
    {"code": "high_court", "name": "High Court", "sort": 2},
    {"code": "tribunal", "name": "Tribunal", "sort": 3},
]

# ~30 Supreme Court case types (code = diary/case-type abbreviation).
SC_CASE_TYPES = [
    ("SLP(C)", "Special Leave Petition (Civil)"), ("SLP(Crl)", "Special Leave Petition (Criminal)"),
    ("C.A.", "Civil Appeal"), ("Crl.A.", "Criminal Appeal"),
    ("W.P.(C)", "Writ Petition (Civil)"), ("W.P.(Crl)", "Writ Petition (Criminal)"),
    ("T.P.(C)", "Transfer Petition (Civil)"), ("T.P.(Crl)", "Transfer Petition (Criminal)"),
    ("R.P.(C)", "Review Petition (Civil)"), ("R.P.(Crl)", "Review Petition (Criminal)"),
    ("Contempt Pet.(C)", "Contempt Petition (Civil)"), ("Contempt Pet.(Crl)", "Contempt Petition (Criminal)"),
    ("Curative Pet.(C)", "Curative Petition (Civil)"), ("Curative Pet.(Crl)", "Curative Petition (Criminal)"),
    ("Suo Motu W.P.(C)", "Suo Motu Writ Petition (Civil)"), ("Suo Motu W.P.(Crl)", "Suo Motu Writ Petition (Criminal)"),
    ("MA", "Miscellaneous Application"), ("IA", "Interlocutory Application"),
    ("Diary No.", "Diary Number (unregistered)"), ("O.S.", "Original Suit"),
    ("Election Pet.(C)", "Election Petition (Civil)"), ("Arbitration Pet.", "Arbitration Petition"),
    ("Death Reference", "Death Reference"), ("Reference", "Presidential / Statutory Reference"),
    ("Suo Motu Contempt", "Suo Motu Contempt Petition"), ("Habeas Corpus", "Habeas Corpus Petition"),
    ("PIL", "Public Interest Litigation"), ("Tax Appeal", "Tax Appeal"),
    ("Service Appeal", "Service Appeal"), ("Land Acquisition Appeal", "Land Acquisition Appeal"),
]

# Tribunal courts seeded in Phase A: structure key -> (code, name, portal,
# case types). Consumer tiers are three courts under one family.
TRIBUNALS = {
    "NCLT": ("NCLT", "National Company Law Tribunal", "https://nclt.gov.in/",
             [("CP", "Company Petition"), ("IA", "Interlocutory Application"),
              ("CA", "Company Application"), ("MA", "Miscellaneous Application"),
              ("TCP", "Transferred Company Petition"), ("IB", "Insolvency Petition (IBC)")]),
    "NCLAT": ("NCLAT", "National Company Law Appellate Tribunal", "https://nclat.nic.in/",
              [("Company Appeal (AT)", "Company Appeal (AT)"), ("Company Appeal (AT) (Insolvency)", "Company Appeal (AT) (Insolvency)"),
               ("Competition Appeal (AT)", "Competition Appeal (AT)"), ("IA", "Interlocutory Application")]),
    "ITAT": ("ITAT", "Income Tax Appellate Tribunal", "https://itat.gov.in/",
             [("ITA", "Income Tax Appeal"), ("MA", "Miscellaneous Application"),
              ("CO", "Cross Objection"), ("SA", "Stay Application"), ("WT Appeal", "Wealth Tax Appeal")]),
    "GSTAT": ("GSTAT", "GST Appellate Tribunal", None,
              [("Appeal", "GST Appeal"), ("MA", "Miscellaneous Application"), ("Cross Objection", "Cross Objection")]),
    "CESTAT": ("CESTAT", "Customs, Excise and Service Tax Appellate Tribunal", "https://cestat.gov.in/",
               [("Excise Appeal", "Excise Appeal"), ("Customs Appeal", "Customs Appeal"),
                ("Service Tax Appeal", "Service Tax Appeal"), ("MA", "Miscellaneous Application")]),
    "DRT": ("DRT", "Debts Recovery Tribunal", None,
            [("OA", "Original Application"), ("SA", "Securitisation Application"),
             ("MA", "Miscellaneous Application"), ("RA", "Review Application")]),
    "DRAT": ("DRAT", "Debts Recovery Appellate Tribunal", None,
             [("Appeal", "Appeal"), ("MA", "Miscellaneous Application")]),
    "CAT": ("CAT", "Central Administrative Tribunal", "https://cat.gov.in/",
            [("OA", "Original Application"), ("MA", "Miscellaneous Application"),
             ("RA", "Review Application"), ("CP", "Contempt Petition"), ("TA", "Transferred Application")]),
    "AFT": ("AFT", "Armed Forces Tribunal", "https://aftdelhi.nic.in/",
            [("OA", "Original Application"), ("MA", "Miscellaneous Application"), ("RA", "Review Application")]),
    "NCDRC": ("NCDRC", "National Consumer Disputes Redressal Commission", "https://consumerhelpline.gov.in/",
              [("CC", "Consumer Complaint"), ("FA", "First Appeal"), ("RP", "Revision Petition"),
               ("MA", "Miscellaneous Application"), ("EA", "Execution Application")]),
    "State-Consumer-Commissions": ("SCDRC", "State Consumer Disputes Redressal Commission", "https://consumerhelpline.gov.in/",
              [("CC", "Consumer Complaint"), ("FA", "First Appeal"), ("RP", "Revision Petition"),
               ("MA", "Miscellaneous Application"), ("EA", "Execution Application")]),
    "District-Consumer-Commissions": ("DCDRC", "District Consumer Disputes Redressal Commission", "https://consumerhelpline.gov.in/",
              [("CC", "Consumer Complaint"), ("MA", "Miscellaneous Application"), ("EA", "Execution Application")]),
    "SAT-Securities": ("SAT", "Securities Appellate Tribunal", "https://sat.gov.in/",
              [("Appeal", "Appeal"), ("MA", "Miscellaneous Application")]),
    "APTEL": ("APTEL", "Appellate Tribunal for Electricity", "https://aptel.gov.in/",
              [("DFR Appeal", "Appeal (DFR)"), ("IA", "Interlocutory Application"), ("Review Petition", "Review Petition")]),
    "TDSAT": ("TDSAT", "Telecom Disputes Settlement and Appellate Tribunal", "https://tdsat.gov.in/",
              [("Petition", "Petition"), ("Appeal", "Appeal"), ("MA", "Miscellaneous Application")]),
    # Phase F: legacy forum, no benches — lookup routes to HC IPD.
    "IPAB": ("IPAB", "Intellectual Property Appellate Board (legacy, abolished 2021)", None,
             [("Appeal", "Appeal"), ("OA", "Original Application (rectification)")]),
}

# Phase F tribunal adapter config: deep-link template (manual
# official-portal check; {bench}/{case_type}/{case_number}/
# {case_year} placeholders — never fetched by the public adapter),
# identifier schemes (canonical case number + alias identifiers
# stored/searchable on the case), and the adapter note shown in UI.
# Templates point at the official portal with the case identity as
# query parameters for the user's own check; portals that need a
# captcha/login stay needs_manual + structured import.
def _scheme(code, label, example=None, alias=True):
    return {"code": code, "label": label, "example": example, "alias": alias}

_CASE_NO = _scheme("case_number", "Case type + number + year (bench-wise)",
                   "CP 123/2024", alias=False)
TRIBUNAL_ADAPTERS = {
    "NCLT": {
        "template": "https://nclt.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("filing_number", "Filing number", "07111020201234")],
        "note": "Bench is part of the identity — numbers repeat across benches. IA/MA children link via ia_of.",
    },
    "NCLAT": {
        "template": "https://nclat.nic.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("diary_number", "Diary number")],
        "note": "Appeals link to the NCLT case below via appeal_of; each tier keeps its own number.",
    },
    "ITAT": {
        "template": "https://itat.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("ack_number", "Acknowledgement number"),
                    _scheme("assessment_year", "Assessment year (AY)", "2023-24")],
        "note": "Search by appeal number, acknowledgement number, or AY + party.",
    },
    "GSTAT": {
        "template": None,
        "schemes": [_CASE_NO, _scheme("gstin", "GSTIN", "07ABCDE1234F1Z5"),
                    _scheme("arn", "ARN (application reference number)")],
        "note": "No single public portal URL seeded yet (bench rollout) — check the bench/GST portal, then import. GSTIN+ARN identify the underlying appeal.",
    },
    "CESTAT": {
        "template": "https://cestat.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("oio_number", "Order-in-Original (OIO) number"),
                    _scheme("oia_number", "Order-in-Appeal (OIA) number")],
        "note": "OIO/OIA numbers identify the order under appeal.",
    },
    "DRT": {
        "template": None,
        "schemes": [_CASE_NO, _scheme("filing_number", "Filing / diary number")],
        "note": "Tier + instance is part of the identity (DRT Delhi I/II/III are different benches). OA and SA on the same debt link via ia_of/appeal_of.",
    },
    "DRAT": {
        "template": None,
        "schemes": [_CASE_NO, _scheme("filing_number", "Filing / diary number")],
        "note": "Appeals link to the DRT OA/SA below via appeal_of.",
    },
    "CAT": {
        "template": "https://cat.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("diary_number", "Diary number")],
        "note": "Bench is part of the identity — OA numbers repeat across benches.",
    },
    "AFT": {
        "template": "https://aftdelhi.nic.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("diary_number", "Diary number")],
        "note": "Bench is in the canonical key — OA numbers repeat across regional benches.",
    },
    "NCDRC": {
        "template": "https://e-jagriti.gov.in/?case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_scheme("case_number", "e-Jagriti case number", alias=False),
                    _scheme("old_case_number", "Old (pre-e-Jagriti) case number")],
        "note": "Consumer tiers are separate courts (district/state/national); old and new numbers are aliases of one case.",
    },
    "SCDRC": {
        "template": "https://e-jagriti.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_scheme("case_number", "e-Jagriti case number", alias=False),
                    _scheme("old_case_number", "Old (pre-e-Jagriti) case number")],
        "note": "State commission is the bench in the key; old and new numbers are aliases of one case.",
    },
    "DCDRC": {
        "template": "https://e-jagriti.gov.in/?bench={bench}&case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_scheme("case_number", "e-Jagriti case number", alias=False),
                    _scheme("old_case_number", "Old (pre-e-Jagriti) case number")],
        "note": "District commission is the bench in the key; old and new numbers are aliases of one case.",
    },
    "SAT": {
        "template": "https://sat.gov.in/?case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("diary_number", "Diary number")],
        "note": "Single bench (Mumbai); diary number is the pre-registration alias.",
    },
    "APTEL": {
        "template": "https://aptel.gov.in/?case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("dfr_number", "DFR number", "DFR 123/2024")],
        "note": "DFR number is the filing-stage identity; it becomes the appeal number on registration.",
    },
    "TDSAT": {
        "template": "https://tdsat.gov.in/?case_type={case_type}&case_number={case_number}&case_year={case_year}",
        "schemes": [_CASE_NO, _scheme("diary_number", "Diary number")],
        "note": "Single bench (New Delhi).",
    },
    "IPAB": {
        "template": None,
        "schemes": [_scheme("legacy_case_number", "IPAB legacy case number", alias=False)],
        "note": "IPAB was abolished in 2021; its matters transferred to the High Courts (IP Divisions, e.g. Delhi HC IPD). Lookup routes to HC-DELHI — search there by CNR or case number; the IPAB number is kept as an alias.",
        "alias_of": "HC-DELHI",
    },
}

# GSTAT: Principal + 31 state benches (28 states + Delhi, J&K, Puducherry).
GSTAT_STATES = [
    "Andhra Pradesh", "Arunachal Pradesh", "Assam", "Bihar", "Chhattisgarh",
    "Delhi", "Goa", "Gujarat", "Haryana", "Himachal Pradesh",
    "Jammu and Kashmir", "Jharkhand", "Karnataka", "Kerala", "Madhya Pradesh",
    "Maharashtra", "Manipur", "Meghalaya", "Mizoram", "Nagaland", "Odisha",
    "Puducherry", "Punjab", "Rajasthan", "Sikkim", "Tamil Nadu", "Telangana",
    "Tripura", "Uttarakhand", "Uttar Pradesh", "West Bengal",
]
# DRT multi-instance cities: 25 cities + 14 extra instances = 39.
DRT_INSTANCES = {"Delhi": 3, "Mumbai": 3, "Chennai": 3, "Kolkata": 3,
                 "Bengaluru": 2, "Hyderabad": 2, "Ahmedabad": 2,
                 "Chandigarh": 2, "Ernakulam": 2, "Jaipur": 2}
ROMAN = ["I", "II", "III"]

# Verified CNR prefixes only; keyed by court name / bench name fragment.
COURT_CNR = {"High Court of Delhi": ["DLHC"], "Allahabad High Court": ["UPHC"]}
BENCH_CNR = {"Bench at Aurangabad": ["MHAU"]}


def slug(name):
    return re.sub(r"[^A-Z0-9]+", "-", name.upper()).strip("-")


def court(code, family, name, sort, portal=None, cnr=(), live="live",
          identifiers=("cnr", "case_number"), search=("case_number", "party"),
          adapter=None):
    adapter = adapter or {}
    schemes = adapter.get("schemes", [])
    return {"code": code, "family": family, "name": name, "cnr_prefixes": list(cnr),
            "portal_url": portal, "deep_link": portal,
            "deep_link_template": adapter.get("template"),
            "identifier_modes": [s["code"] for s in schemes] or list(identifiers),
            "identifier_schemes": schemes,
            "search_modes": list(search),
            "alias_of": adapter.get("alias_of"),
            "adapter_note": adapter.get("note"),
            "live_status": live, "sort": sort}


def bench(code, court_code, name, sort, portal=None, cnr=(), live="live"):
    return {"code": code, "court": court_code, "name": name, "cnr_prefixes": list(cnr),
            "portal_url": portal, "deep_link": portal, "live_status": live, "sort": sort}


def build(hc_dir, tribunals_path):
    courts, benches, case_types = [], [], []

    courts.append(court("SC", "supreme_court", "Supreme Court of India", 1,
                        portal="https://www.sci.gov.in/", cnr=["SCIN"],
                        identifiers=("cnr", "diary_number", "case_number"),
                        search=("diary_number", "case_number", "party", "advocate")))
    benches.append(bench("SC:PB", "SC", "Principal Bench, New Delhi", 1,
                         portal="https://www.sci.gov.in/", cnr=["SCIN"]))
    for i, (code, label) in enumerate(SC_CASE_TYPES, 1):
        case_types.append({"court": "SC", "bench": "SC:PB", "code": code,
                           "label": f"{code} — {label}", "sort": i})

    # High Courts: court-codes.json names, benches + case types from CSV.
    hc_names = json.loads((hc_dir / "court-codes.json").read_text())
    rows = list(csv.DictReader((hc_dir / "highcourt_case_type_dropdown_full.csv").open()))
    bench_rows = {}
    for r in rows:
        bench_rows.setdefault((r["repo_court_code"], r["portal_bench_code"]),
                              r["portal_bench_name"])
    def hc_code(name):
        return "HC-" + slug(name.replace("High Court of ", "").replace("High Court for State of ", "")
                            .replace(" High Court", ""))
    code_by_repo = {repo: hc_code(name) for repo, name in hc_names.items()}
    for sort, (repo_code, name) in enumerate(
            sorted(hc_names.items(), key=lambda kv: code_by_repo[kv[0]]), 1):
        code = code_by_repo[repo_code]
        courts.append(court(code, "high_court", name, sort, portal=HC_PORTAL,
                            cnr=COURT_CNR.get(name, ()),
                            identifiers=("cnr", "case_number", "filing_number"),
                            search=("cnr", "case_number", "party", "advocate", "fir")))
        own = sorted((b for (c, b) in bench_rows if c == repo_code), key=int)
        for bsort, bcode in enumerate(own, 1):
            bname = bench_rows[(repo_code, bcode)]
            benches.append(bench(f"{code}:{bcode}", code, bname, bsort,
                                 portal=HC_PORTAL, cnr=BENCH_CNR.get(bname, ())))
    seen = set()
    for r in rows:
        ccode = code_by_repo[r["repo_court_code"]]
        key = (ccode, f"{ccode}:{r['portal_bench_code']}", r["case_type_option_value"])
        if key in seen:
            continue
        seen.add(key)
        case_types.append({"court": ccode, "bench": key[1],
                           "code": r["case_type_option_value"],
                           "label": r["case_type_option_label"],
                           "sort": len(case_types)})

    # Tribunals from structure + corrections.
    structure = json.loads(Path(tribunals_path).read_text())
    for sort, (key, (code, name, portal, types)) in enumerate(TRIBUNALS.items(), 1):
        live = ("partial" if code in ("GSTAT", "DRT")
                else "not_live" if code == "IPAB" else "live")
        courts.append(court(code, "tribunal", name, sort, portal=portal, live=live,
                            identifiers=("case_number", "diary_number"),
                            search=("case_number", "party", "alias"),
                            adapter=TRIBUNAL_ADAPTERS.get(code)))
        names = list(structure.get(key, []))
        if code == "GSTAT":
            known = {n for n in names if "Principal" not in n}
            benches.append(bench("GSTAT:PB", code, "Principal Bench, New Delhi", 1,
                                 live="partial"))
            for i, state in enumerate(GSTAT_STATES, 2):
                benches.append(bench(f"GSTAT:{slug(state)}", code, f"{state} Bench", i,
                                     live="partial" if state in known or
                                     (state == "Assam" and "North-East (Guwahati)" in known)
                                     else "not_live"))
        elif code == "DRT":
            i = 0
            for city in names:
                for n in range(DRT_INSTANCES.get(city, 1)):
                    i += 1
                    multi = DRT_INSTANCES.get(city, 1) > 1
                    label = f"DRT {city} {ROMAN[n]}" if multi else f"DRT {city}"
                    benches.append(bench(f"DRT:{slug(city)}-{n + 1}", code, label, i,
                                         live="partial" if multi else "live"))
        else:
            if code == "NCLT":  # 15 in structure + New Delhi Bench = 16
                names = names[:1] + ["New Delhi Bench"] + names[1:]
            for i, bname in enumerate(names, 1):
                benches.append(bench(f"{code}:{slug(bname)}", code, bname, i, portal=portal))
        for i, (tcode, label) in enumerate(types, 1):
            case_types.append({"court": code, "bench": None, "code": tcode,
                               "label": f"{tcode} — {label}", "sort": i})

    return {"families": FAMILIES, "courts": courts, "benches": benches,
            "case_types": case_types}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hc-dir", default=str(Path.home() / "workspace/hc-upstream"))
    ap.add_argument("--tribunals", default=str(Path.home() / "workspace/tribunals/tribunals_structure.json"))
    ap.add_argument("--out", default=str(ROOT / "crates/server/src/court_registry_seed.json"))
    args = ap.parse_args()
    seed = build(Path(args.hc_dir), args.tribunals)
    Path(args.out).write_text(json.dumps(seed, ensure_ascii=False, separators=(",", ":")) + "\n")
    for fam in ("supreme_court", "high_court", "tribunal"):
        cs = [c for c in seed["courts"] if c["family"] == fam]
        codes = {c["code"] for c in cs}
        print(f"{fam}: courts={len(cs)} "
              f"benches={sum(1 for b in seed['benches'] if b['court'] in codes)} "
              f"case_types={sum(1 for t in seed['case_types'] if t['court'] in codes)}")
    print(f"total: families={len(seed['families'])} courts={len(seed['courts'])} "
          f"benches={len(seed['benches'])} case_types={len(seed['case_types'])} -> {args.out}")


if __name__ == "__main__":
    main()
