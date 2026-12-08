# ---------- Build stage ----------
FROM node:24-alpine AS builder
WORKDIR /app

COPY package*.json ./
RUN npm ci

COPY . .

ARG VITE_BASE_URL=/api
ENV VITE_BASE_URL=${VITE_BASE_URL}

RUN npm run build

# ---------- Runtime stage ----------
FROM nginx:alpine
WORKDIR /usr/share/nginx/html

COPY --from=builder /app/dist ./

# The official nginx entrypoint renders templates from this directory with
# envsubst before starting nginx. FAUCET_API_ORIGIN is therefore a runtime
# setting: the value below is only the image default, and a container
# environment variable overrides it without rebuilding the image.
COPY nginx.conf.template /etc/nginx/templates/default.conf.template
ENV FAUCET_API_ORIGIN=http://host.docker.internal:40470
# Substitute only the faucet upstream. Nginx runtime variables such as $host,
# $remote_addr and $uri must reach nginx untouched.
ENV NGINX_ENVSUBST_FILTER=FAUCET_API_ORIGIN

EXPOSE 80
CMD ["nginx", "-g", "daemon off;"]
