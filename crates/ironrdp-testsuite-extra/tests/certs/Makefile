CERT_KEY=server-key.pem
CERT_FILE=server-cert.pem
DAYS=365
RSA_BITS=2048
SUBJECT=/C=US/ST=Test/L=Test/O=Test/OU=Test/CN=localhost

CERT_KEY_PKCS1=server-key-pkcs1.pem
EC_KEY_SEC1=ec-key-sec1.pem

.PHONY: all clean certs

all: $(CERT_KEY) $(CERT_FILE) $(CERT_KEY_PKCS1) $(EC_KEY_SEC1)

$(CERT_KEY) $(CERT_FILE):
	openssl req -x509 -nodes -days $(DAYS) -newkey rsa:$(RSA_BITS) \
		-keyout $(CERT_KEY) -out $(CERT_FILE) \
		-subj "$(SUBJECT)"

# The server key again, as a PKCS#1 RSAPrivateKey ("RSA PRIVATE KEY").
$(CERT_KEY_PKCS1): $(CERT_KEY)
	openssl rsa -traditional -in $(CERT_KEY) -out $(CERT_KEY_PKCS1)

# A P-256 key as a SEC1 ECPrivateKey ("EC PRIVATE KEY").
$(EC_KEY_SEC1):
	openssl ecparam -name prime256v1 -genkey -noout -out $(EC_KEY_SEC1)

clean:
	rm -f $(CERT_KEY) $(CERT_FILE) $(CERT_KEY_PKCS1) $(EC_KEY_SEC1)
