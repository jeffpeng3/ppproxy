FROM alpine:latest

# iproute2 provides tc, used to pin the outer source port (see init.sh).
RUN apk add --no-cache iproute2
# ethtool disables the vxlan tx checksum offload (see init.sh).
RUN apk add --no-cache ethtool
RUN apk add --no-cache tzdata
RUN apk add --no-cache curl

WORKDIR /app
COPY client/init.sh .

ENV TZ=Asia/Taipei

HEALTHCHECK \
  --interval=30s \
  --timeout=10s \
  --retries=3 \
  --start-period=2s \
  CMD sh -c "curl -m 1 -I 1.1.1.1 || exit 1"

CMD ["sh", "init.sh"]
