"""Fake boto3 clients + shard fixtures for executor tests (no network)."""
import io
import json
from datetime import datetime, timezone
from pathlib import Path


class FakeClientError(Exception):
    def __init__(self, code, message=""):
        super().__init__(f"{code}: {message}")
        self.response = {"Error": {"Code": code, "Message": message}}


class FakeS3:
    """In-memory S3 with the subset of calls the executor uses."""

    def __init__(self):
        self.objects = {}  # (bucket, key) -> bytes
        self.calls = []

    def _etag(self, data):
        return f'"{abs(hash(data)) % 10**12:012d}"'

    def put_object(self, Bucket, Key, Body, IfMatch=None, **kw):
        self.calls.append(("put_object", Bucket, Key))
        if IfMatch is not None:
            cur = self.objects.get((Bucket, Key))
            if cur is None or self._etag(cur) != IfMatch:
                raise FakeClientError("PreconditionFailed", "ETag mismatch")
        if isinstance(Body, str):
            Body = Body.encode("utf-8")
        self.objects[(Bucket, Key)] = Body
        return {"ETag": self._etag(Body)}

    def get_object(self, Bucket, Key, **kw):
        self.calls.append(("get_object", Bucket, Key))
        data = self.objects.get((Bucket, Key))
        if data is None:
            raise FakeClientError("NoSuchKey", Key)
        return {"Body": io.BytesIO(data), "ETag": self._etag(data)}

    def head_object(self, Bucket, Key, **kw):
        self.calls.append(("head_object", Bucket, Key))
        if (Bucket, Key) not in self.objects:
            raise FakeClientError("404", "Not Found")
        return {}

    def delete_object(self, Bucket, Key, **kw):
        self.calls.append(("delete_object", Bucket, Key))
        self.objects.pop((Bucket, Key), None)
        return {}

    def list_objects_v2(self, Bucket, Prefix="", Delimiter=None,
                        ContinuationToken=None, **kw):
        self.calls.append(("list_objects_v2", Bucket, Prefix))
        keys = sorted(k for (b, k) in self.objects
                      if b == Bucket and k.startswith(Prefix))
        contents, prefixes = [], set()
        for key in keys:
            rest = key[len(Prefix):]
            if Delimiter and Delimiter in rest:
                prefixes.add(Prefix + rest.split(Delimiter)[0] + Delimiter)
            else:
                contents.append({"Key": key})
        resp = {"Contents": contents, "IsTruncated": False}
        if prefixes:
            resp["CommonPrefixes"] = [{"Prefix": p} for p in sorted(prefixes)]
        return resp

    # test helpers ------------------------------------------------------
    def put_text(self, bucket, key, text):
        self.objects[(bucket, key)] = text.encode("utf-8")

    def get_text(self, bucket, key):
        data = self.objects.get((bucket, key))
        return data.decode("utf-8") if data is not None else None

    def get_json(self, bucket, key):
        text = self.get_text(bucket, key)
        return json.loads(text) if text is not None else None


class FakeEC2:
    """Fake EC2: Spot history, launch, state, terminate."""

    def __init__(self, prices=None, on_launch=None):
        # prices: list of (az, price, timestamp) history entries
        self.prices = prices if prices is not None else [("ap-south-1a", 2.10,
                                  datetime(2026, 12, 2, tzinfo=timezone.utc)),
                                 ("ap-south-1b", 2.30,
                                  datetime(2026, 12, 2, tzinfo=timezone.utc))]
        self.on_launch = on_launch
        self.run_instances_calls = []
        self.terminate_calls = []
        self.instances = {}  # id -> state name
        self._counter = 0
        self.price_history_calls = 0

    def describe_spot_price_history(self, InstanceTypes, ProductDescriptions,
                                    AvailabilityZone=None, StartTime=None,
                                    EndTime=None, MaxResults=None,
                                    NextToken=None):
        self.price_history_calls += 1
        entries = []
        for az, price, ts in self.prices:
            if AvailabilityZone and az != AvailabilityZone:
                continue
            entries.append({"AvailabilityZone": az, "SpotPrice": str(price),
                            "Timestamp": ts,
                            "InstanceType": InstanceTypes[0]})
        return {"SpotPriceHistory": entries}

    def describe_subnets(self, Filters=None, SubnetIds=None):
        if SubnetIds:
            return {"Subnets": [{"SubnetId": SubnetIds[0],
                                 "AvailabilityZone": "ap-south-1a"}]}
        az = "ap-south-1a"
        for f in Filters or []:
            if f["Name"] == "availability-zone":
                az = f["Values"][0]
        return {"Subnets": [{"SubnetId": f"subnet-{az}",
                             "AvailabilityZone": az}]}

    def describe_images(self, Owners, Filters):
        return {"Images": [{"ImageId": "ami-0123456789abcdef0",
                            "CreationDate": "2026-11-01T00:00:00.000Z"}]}

    def describe_snapshots(self, SnapshotIds):
        return {"Snapshots": [{"SnapshotId": SnapshotIds[0],
                               "VolumeSize": 150}]}

    def run_instances(self, **kwargs):
        self.run_instances_calls.append(kwargs)
        self._counter += 1
        iid = f"i-fake{self._counter:04d}"
        self.instances[iid] = "running"
        tags = []
        for spec in kwargs.get("TagSpecifications", []):
            if spec.get("ResourceType") == "instance":
                tags = spec.get("Tags", [])
        subnet = (kwargs.get("NetworkInterfaces") or [{}])[0].get(
            "SubnetId", "")
        az = subnet[len("subnet-"):] if subnet.startswith("subnet-") \
            else "ap-south-1a"
        self.instance_meta = getattr(self, "instance_meta", {})
        self.instance_meta[iid] = {
            "InstanceType": kwargs.get("InstanceType", "g5.12xlarge"),
            "AvailabilityZone": az, "Tags": tags,
            "LaunchTime": datetime.now(timezone.utc)}
        if self.on_launch:
            self.on_launch(iid, kwargs)
        return {"Instances": [{"InstanceId": iid,
                               "LaunchTime": datetime.now(timezone.utc)}]}

    def describe_instances(self, InstanceIds=None, Filters=None,
                           NextToken=None):
        meta = getattr(self, "instance_meta", {})

        def shape(i):
            m = meta.get(i, {})
            return {"InstanceId": i,
                    "InstanceType": m.get("InstanceType", "g5.12xlarge"),
                    "Placement": {"AvailabilityZone":
                                  m.get("AvailabilityZone",
                                        "ap-south-1a")},
                    "State": {"Name": self.instances.get(i, "terminated")},
                    "LaunchTime": m.get("LaunchTime",
                                        datetime.now(timezone.utc)),
                    "Tags": m.get("Tags", [])}

        if InstanceIds:
            insts = [shape(i) for i in InstanceIds]
        else:
            insts = [shape(i) for i, s in self.instances.items()
                     if s in ("pending", "running")]
        return {"Reservations": [{"Instances": insts}] if insts else []}

    def terminate_instances(self, InstanceIds):
        self.terminate_calls.extend(InstanceIds)
        for i in InstanceIds:
            self.instances[i] = "terminated"
        return {}


class FakeBoto3:
    """Stand-in for the boto3 module: client() returns the fakes."""

    def __init__(self, ec2, s3):
        self._clients = {"ec2": ec2, "s3": s3}
        self.client_calls = []

    def client(self, name, region_name=None, **kw):
        self.client_calls.append(name)
        return self._clients[name]


# ---------------------------------------------------------------------------
# Shard fixtures
# ---------------------------------------------------------------------------

def make_records(n=20, family="HC", texts_per_record=3):
    records = []
    for i in range(n):
        records.append({
            "rid": f"r-{i:03d}",
            "family": family,
            "doc_id": f"doc-{i // 4:03d}",
            "source_uri": f"s3://corpus/{family}/doc-{i // 4:03d}.pdf",
            "title": f"Case {i} v. State",
            "chunk_ids": [f"chunk-{i:03d}-{j}" for j in range(texts_per_record)],
            "texts": [f"Chunk {j} of record {i}: the court held accordingly."
                      for j in range(texts_per_record)],
            "ordinals": list(range(texts_per_record)),
        })
    return records


def make_texts(n=20):
    return [{"id": f"t-{i:03d}",
             "text": f"Embedding text {i} about Section 420 IPC."}
            for i in range(n)]


def write_shard_dir(root, family="HC", shard_id="shard-0001", n=20,
                    stages=None):
    """Create DIR/{family}/{shard_id}/ with records/texts/manifest."""
    shard_dir = Path(root) / family / shard_id
    shard_dir.mkdir(parents=True, exist_ok=True)
    records = make_records(n, family=family)
    (shard_dir / "records.jsonl").write_text(
        "".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
    (shard_dir / "texts.jsonl").write_text(
        "".join(json.dumps(t) + "\n" for t in make_texts(n)), encoding="utf-8")
    manifest = {
        "family": family, "shard_id": shard_id,
        "stages": stages or {
            "extract": {"state": "pending"},
            "embed": {"state": "pending"},
        },
    }
    (shard_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=1), encoding="utf-8")
    return shard_dir


def seed_s3_shard(s3, bucket, family="HC", shard_id="shard-0001", n=20):
    prefix = f"_bootstrap/jv-phasec/{family}/{shard_id}"
    records = make_records(n, family=family)
    s3.put_text(bucket, f"{prefix}/records.jsonl",
                "".join(json.dumps(r) + "\n" for r in records))
    s3.put_text(bucket, f"{prefix}/texts.jsonl",
                "".join(json.dumps(t) + "\n" for t in make_texts(n)))
    s3.put_text(bucket, f"{prefix}/manifest.json", json.dumps({
        "family": family, "shard_id": shard_id,
        "stages": {"extract": {"state": "pending"},
                   "embed": {"state": "pending"}}}))
    return prefix
