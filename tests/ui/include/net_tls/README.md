# Loopback TLS test credentials

The CA certificate and the localhost certificate and key are public test fixtures. The tests add this CA to the client's roots explicitly. The server certificate is valid only for the DNS name `localhost`, so the tests can also verify rejection of an IP address.
