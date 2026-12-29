# Documentation

- [server_benchmarks.md](server_benchmarks.md): what we changed in the server and what each change did.
- [client_benchmarks.md](client_benchmarks.md): the same for the load generator.
- [AF_XDP.md](AF_XDP.md): how the server gets packets directly from the network card, with eBPF. Step by step.
- [hetzner_setup.md](hetzner_setup.md): how to tune real machines by hand. `ansible/` does this for you.
- `figures/`: the architecture picture, the charts of the server results and older load reports.

To run benchmarks, see [bench/README.md](../bench/README.md).
