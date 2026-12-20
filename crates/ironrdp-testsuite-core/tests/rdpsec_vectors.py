#!/usr/bin/env python3
"""Regenerate the independent RC4 packet vectors used by rdpsec.rs."""

import hashlib
import json


PAD1 = bytes([0x36]) * 40
PAD2 = bytes([0x5C]) * 48
SALT_40 = bytes([0xD1, 0x26, 0x9E])
CLIENT_RANDOM = bytes([0x11]) * 32
SERVER_RANDOM = bytes([0x22]) * 32
PLAINTEXT = b"The quick brown fox jumps over the lazy dog"
SECOND_PLAINTEXT = b"second"
SYNC_BODY = bytes([3, 0, 0])


class Rc4:
    def __init__(self, key):
        self.state = list(range(256))
        j = 0
        for i in range(256):
            j = (j + self.state[i] + key[i % len(key)]) % 256
            self.state[i], self.state[j] = self.state[j], self.state[i]
        self.i = 0
        self.j = 0

    def apply(self, data):
        output = bytearray()
        for value in data:
            self.i = (self.i + 1) % 256
            self.j = (self.j + self.state[self.i]) % 256
            self.state[self.i], self.state[self.j] = self.state[self.j], self.state[self.i]
            key_byte = self.state[(self.state[self.i] + self.state[self.j]) % 256]
            output.append(value ^ key_byte)
        return bytes(output)


def md5(data):
    return hashlib.md5(data).digest()


def sha1(data):
    return hashlib.sha1(data).digest()


def salted_hash(master, tag):
    digest = sha1(tag + master + CLIENT_RANDOM + SERVER_RANDOM)
    return md5(master + digest)


def initial_keys(method):
    salt_length = {40: 3, 56: 1, 128: 0}[method]
    key_length = 16 if method == 128 else 8
    pre_master = CLIENT_RANDOM[:24] + SERVER_RANDOM[:24]
    master = b"".join(salted_hash(pre_master, tag) for tag in (b"A", b"BB", b"CCC"))

    def reduce(key):
        result = bytearray(key[:key_length])
        result[:salt_length] = SALT_40[:salt_length]
        return bytes(result)

    def final_hash(tag):
        return md5(salted_hash(master, tag) + CLIENT_RANDOM + SERVER_RANDOM)

    return (
        reduce(salted_hash(master, b"X")),
        reduce(final_hash(b"ZZZ")),
        reduce(final_hash(b"YY")),
    )


def signature(sign_key, data, count=None):
    digest = hashlib.sha1()
    digest.update(sign_key)
    digest.update(PAD1)
    digest.update(len(data).to_bytes(4, "little"))
    digest.update(data)
    if count is not None:
        digest.update(count.to_bytes(4, "little"))
    return md5(sign_key + PAD2 + digest.digest())[:8]


def update_key(initial_key, current_key, salt_length):
    temporary = md5(initial_key + PAD2 + sha1(initial_key + PAD1 + current_key))
    temporary = temporary[: len(initial_key)]
    updated = bytearray(Rc4(temporary).apply(temporary))
    updated[:salt_length] = SALT_40[:salt_length]
    return bytes(updated)


def vectors(method):
    salt_length = {40: 3, 56: 1, 128: 0}[method]
    sign_key, client_key, server_key = initial_keys(method)

    client_cipher = Rc4(client_key)
    client_first = signature(sign_key, PLAINTEXT) + client_cipher.apply(PLAINTEXT)
    client_second = signature(sign_key, SECOND_PLAINTEXT) + client_cipher.apply(SECOND_PLAINTEXT)

    client_rollover = Rc4(client_key)
    last_client_byte = client_rollover.apply(bytes([0x60]) * 4096)[-1]
    client_key = update_key(client_key, client_key, salt_length)
    next_client_byte = Rc4(client_key).apply(bytes([0x60]))[0]

    server_cipher = Rc4(server_key)
    for _ in range(4096):
        server_cipher.apply(SYNC_BODY)
    server_key = update_key(server_key, server_key, salt_length)
    server_cipher = Rc4(server_key)
    server_first = signature(sign_key, SYNC_BODY, 4096) + server_cipher.apply(SYNC_BODY)
    server_second = signature(sign_key, SYNC_BODY, 4097) + server_cipher.apply(SYNC_BODY)

    return {
        "client_first": client_first.hex(),
        "client_second": client_second.hex(),
        "client_rollover": bytes([last_client_byte, next_client_byte]).hex(),
        "server_initial_key": initial_keys(method)[2].hex(),
        "server_mac": signature(sign_key, SYNC_BODY).hex(),
        "server_rollover": ["c00d" + server_first.hex(), "c00d" + server_second.hex()],
    }


if __name__ == "__main__":
    assert Rc4(b"Key").apply(b"Plaintext").hex() == "bbf316e8d940af0ad3"
    print(json.dumps({method: vectors(method) for method in (40, 56, 128)}, indent=2))
